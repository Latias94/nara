use std::{
    collections::HashMap,
    ops::Range,
    sync::{Arc, Weak},
};

use bytemuck::{Pod, Zeroable};
use nara_core::{Mat3, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::Entity;
use nara_render_3d::{RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    RenderViewId,
    gpu::{GpuAllocationId, GpuContext, WgpuRenderError},
};
use nara_render_data_3d::{TerrainMaterialSet3d, TerrainMaterialSplat3d};

use crate::{
    Heightfield3dAsset,
    clipmap::{MAX_RINGS, ring_transforms},
    foliage::{
        BLADE_SIZE, CULL_LANES, FoliageLimits, GROUP_SCAN_SIZE, effective_clump_strength,
        effective_spacing, foliage_envelope, species_kind_discriminant,
    },
    gpu::{
        Surface, ViewUniform, buffer_layout, finite, immutable_buffer, padded_mat3, rgb,
        sampler_entry, sampler_layout, texture_entry, texture_layout,
    },
    heightfield::SharedHeightfieldBuffers,
    interactors::interactor_buffer,
    shader::builtin::{
        FOLIAGE_3D, FOLIAGE_CULL_3D, FOLIAGE_CULL_3D_CS_COUNT_WORKGROUP_SIZE,
        FOLIAGE_CULL_3D_CS_MAIN_WORKGROUP_SIZE, FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE, dispatch,
    },
};

#[cfg(test)]
use super::trail::trail_compute_layout_entries;
use super::{
    FoliageField3d, TerrainClipmap,
    trail::{TrailSampleBinding, trail_clamp_sampler, trail_motion_layout_entries},
};

const _: () = assert!(
    FOLIAGE_CULL_3D_CS_COUNT_WORKGROUP_SIZE[0] == FOLIAGE_CULL_3D_CS_MAIN_WORKGROUP_SIZE[0]
);
const _: () = assert!(FOLIAGE_CULL_3D_CS_COUNT_WORKGROUP_SIZE[0] == CULL_LANES);
use crate::gpu::{
    PipelineKey,
    retention::{LastUse, ShrinkTracker},
};
use nara_render_core::gpu::{GpuByteBudget, MeteredAllocation};
const POLICY: crate::GpuRetentionPolicy = crate::GpuRetentionPolicy::FOLIAGE;
const INDIRECT_STRIDE: u64 = size_of::<[u32; 4]>() as u64;
const INDIRECT_INITIAL: [[u32; 4]; 2] = [[0; 4]; 2];

fn device_limits(limits: &wgpu::Limits) -> FoliageLimits {
    // cs_scan uses one group with a shared pair per lane. cs_count uses four mask words.
    let scan = FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE[0];
    let lanes = scan.max(CULL_LANES);
    if limits.max_compute_workgroup_size_x < lanes
        || limits.max_compute_invocations_per_workgroup < lanes
        || limits.max_compute_workgroup_storage_size < (8 * scan).max(16)
    {
        return FoliageLimits::new(0, 0);
    }
    FoliageLimits::new(
        limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size),
        limits.max_compute_workgroups_per_dimension,
    )
}

mod pipeline;
pub(super) use pipeline::BladePass;
mod slot;
mod uniform;
use slot::*;
pub(super) use uniform::FoliageUniform;
type HeightfieldKey = (usize, usize, u64);

#[derive(Clone, Copy, PartialEq, Eq)]
enum TerrainSplatKey {
    Heightfield(HeightfieldKey),
    Indexed(Entity, GpuAllocationId),
}

struct HeightfieldBuffers {
    source: Weak<Heightfield3dAsset>,
    samples: Weak<[f32]>,
    heights: wgpu::Buffer,
    splats: wgpu::Buffer,
}

struct IndexedTerrainSplatBuffer {
    source: Weak<TerrainMaterialSplat3d>,
    record: Arc<crate::heightfield::IndexedSplat>,
    last_used: LastUse,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct MotionGroupKey {
    selection: usize,
    trail_residency: GpuAllocationId,
}

struct MotionBindings {
    noise_residency: GpuAllocationId,
    groups: [Option<wgpu::BindGroup>; 2],
    last_used: LastUse,
}

type MotionKey = (RenderViewId, bool, usize);
struct ViewMotion {
    interactors: MeteredAllocation<wgpu::Buffer>,
    bindings: HashMap<MotionGroupKey, MotionBindings>,
    last_used: LastUse,
}

pub(super) struct FoliageGpu {
    pub(super) epoch: nara_render_core::gpu::GpuEpoch,
    compute: [wgpu::ComputePipeline; 3],
    compute_layout: wgpu::BindGroupLayout,
    scratch_layout: wgpu::BindGroupLayout,
    accumulation_fallback: wgpu::TextureView,
    scratch: Option<CullScratch>,
    render_shader: wgpu::ShaderModule,
    sample_shader: std::sync::OnceLock<wgpu::ShaderModule>,
    render_layout: wgpu::BindGroupLayout,
    motion_layout: wgpu::BindGroupLayout,
    wind_sampler: wgpu::Sampler,
    trail_sampler: wgpu::Sampler,
    // Shadow cascades share a buffer through ordered encoder copies. The camera retains its
    // rows separately because color reuses the depth prepass's blade data.
    motion: HashMap<MotionKey, ViewMotion>,
    pipeline_layout: Option<wgpu::PipelineLayout>,
    depth_layout: wgpu::PipelineLayout,
    pub(super) lighting: crate::gpu::WorldLighting,
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipelines: HashMap<PipelineKey, wgpu::RenderPipeline>,
    heightfield_buffers: SharedHeightfieldBuffers,
    fields: HashMap<HeightfieldKey, HeightfieldBuffers>,
    indexed_splats: HashMap<Entity, IndexedTerrainSplatBuffer>,
    slots: Vec<Slot>,
    pub(super) budget: GpuByteBudget,
}

impl FoliageGpu {
    pub(super) fn prepare_motion_buffers(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: MotionKey,
        source: &wgpu::Buffer,
        range: Range<u64>,
    ) -> Result<(), WgpuRenderError> {
        let motion = match self.motion.entry(key) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(ViewMotion {
                interactors: interactor_buffer(gpu, "nara_foliage3d_interactors", &self.budget)?,
                bindings: HashMap::new(),
                last_used: Default::default(),
            }),
        };
        gpu.uploads().retain_charge(&motion.interactors);
        let interactors = motion.interactors.get(gpu.gpu_context().epoch())?;
        motion.last_used.touch();
        if !range.is_empty() {
            gpu.encoder().copy_buffer_to_buffer(
                source,
                range.start,
                interactors,
                0,
                range.end - range.start,
            );
        }
        Ok(())
    }

    pub(super) fn prepare_motion_binding(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        motion_key: MotionKey,
        wind: &nara_render_3d::WindField3d,
        trail: &TrailSampleBinding,
    ) -> (MotionGroupKey, usize, wgpu::BindGroup) {
        let motion = self
            .motion
            .get_mut(&motion_key)
            .expect("view motion buffers prepared");
        motion.last_used.touch();
        let key = MotionGroupKey {
            selection: motion_key.2,
            trail_residency: trail.residency,
        };
        let parity = trail.slot_parity & 1;
        let interactors = motion
            .interactors
            .get(gpu.gpu_context().epoch())
            .expect("prepared motion epoch");
        let entry = motion
            .bindings
            .entry(key)
            .or_insert_with(|| MotionBindings {
                noise_residency: wind.noise_residency,
                groups: [None, None],
                last_used: Default::default(),
            });
        if !entry.noise_residency.is_live() || entry.noise_residency != wind.noise_residency {
            entry.noise_residency = wind.noise_residency;
            entry.groups = [None, None];
        }
        entry.last_used.touch();
        let group = entry.groups[parity]
            .get_or_insert_with(|| {
                nara_render_core::gpu::GpuContext::create_bind_group(
                    gpu.device(),
                    &wgpu::BindGroupDescriptor {
                        label: Some("nara_foliage3d_motion"),
                        layout: &self.motion_layout,
                        entries: &[
                            texture_entry(0, &wind.noise),
                            sampler_entry(1, &self.wind_sampler),
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: interactors.as_entire_binding(),
                            },
                            texture_entry(3, &trail.view),
                            sampler_entry(4, &self.trail_sampler),
                        ],
                    },
                )
            })
            .clone();
        (key, parity, group)
    }

    pub(super) fn blade_limit(device: &wgpu::Device) -> FoliageLimits {
        device_limits(&device.limits())
    }

    pub(super) fn settle(&mut self, now: Option<u64>) {
        self.motion.retain(|_, motion| {
            motion
                .bindings
                .retain(|_, binding| binding.last_used.retain(now, POLICY));
            motion.last_used.retain(now, POLICY)
        });
        self.indexed_splats
            .retain(|_, s| s.last_used.retain(now, POLICY));
        self.slots.retain_mut(|slot| slot.settle(now));
        if self.slots.is_empty() {
            self.scratch = None;
        }
    }
    pub(super) fn prune_bindings(&mut self) {
        for motion in self.motion.values_mut() {
            motion.bindings.retain(|key, bindings| {
                bindings.noise_residency.is_live() && key.trail_residency.is_live()
            });
        }
        self.fields
            .retain(|_, field| field.source.strong_count() > 0 && field.samples.strong_count() > 0);
        for slot in &mut self.slots {
            slot.motion = None;
            for page in &mut slot.cull {
                if page
                    .as_ref()
                    .is_some_and(|((keys, splat_key), accum_id, _)| {
                        keys.iter().any(|key| !self.fields.contains_key(key))
                            || accum_id.is_some_and(|id| !id.is_live())
                            || match *splat_key {
                                TerrainSplatKey::Heightfield(key) => {
                                    !self.fields.contains_key(&key)
                                }
                                TerrainSplatKey::Indexed(entity, rev) => self
                                    .indexed_splats
                                    .get(&entity)
                                    .is_none_or(|cached| cached.record.residency.id() != rev),
                            }
                    })
                {
                    *page = None;
                }
            }
        }
    }

    fn cache_heightfield(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        asset: &Arc<Heightfield3dAsset>,
        samples: &Arc<[f32]>,
    ) -> Result<HeightfieldKey, WgpuRenderError> {
        let key = (
            Arc::as_ptr(asset) as usize,
            samples.as_ptr() as usize,
            asset.generation(),
        );
        let source = Arc::downgrade(asset);
        if !self
            .fields
            .get(&key)
            .is_some_and(|cached| Weak::ptr_eq(&cached.source, &source))
        {
            let (heights, splats) = if Arc::ptr_eq(samples, asset.heights()) {
                self.heightfield_buffers.get(gpu, asset)?
            } else {
                self.heightfield_buffers
                    .terrain_samples(gpu, asset, samples)?
            };
            self.fields.insert(
                key,
                HeightfieldBuffers {
                    source,
                    samples: Arc::downgrade(samples),
                    heights,
                    splats,
                },
            );
        }

        Ok(key)
    }

    fn cache_indexed_terrain_splat(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: Entity,
        splat: &Arc<TerrainMaterialSplat3d>,
    ) -> Result<TerrainSplatKey, WgpuRenderError> {
        // Reuse the canonical sample identity on an unchanged local snapshot,
        // but always resolve the device record in case terrain replaced it.
        let source = Arc::downgrade(splat);
        let canonical = self
            .indexed_splats
            .get(&entity)
            .filter(|cached| Weak::ptr_eq(&cached.source, &source))
            .map_or(splat, |cached| &cached.record.source);
        let record = self.heightfield_buffers.indexed(gpu, entity, canonical)?;
        let revision = record.residency.id();
        let entry = self
            .indexed_splats
            .entry(entity)
            .and_modify(|entry| {
                entry.source = source.clone();
                entry.record = record.clone();
            })
            .or_insert_with(|| IndexedTerrainSplatBuffer {
                source,
                record,
                last_used: Default::default(),
            });
        entry.last_used.touch();
        Ok(TerrainSplatKey::Indexed(entity, revision))
    }

    // Depth and color share blade data. Only color sees the final cascade and lighting bindings.
    pub(super) fn refresh_view(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        draws: Range<usize>,
        view: &RenderFeature3dView<'_>,
        light_mask: Option<nara_render_3d::ProjectedLightMask>,
    ) -> Result<(), WgpuRenderError> {
        let uniform = ViewUniform::new(view, view.raster_relative_world_to_clip, light_mask);
        let upload = gpu.upload_buffer(
            "nara_foliage3d_color_view",
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::bytes_of(&uniform),
        )?;
        for slot in &self.slots[draws] {
            gpu.encoder().copy_buffer_to_buffer(
                &upload,
                0,
                &slot.parameters,
                0,
                size_of::<ViewUniform>() as u64,
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_draw(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        index: usize,
        [heights, splats]: [&Arc<Heightfield3dAsset>; 2],
        clipmap: Option<&TerrainClipmap>,
        needs_coverage: bool,
        motion: (MotionGroupKey, usize, wgpu::BindGroup),
        accumulation: Option<&(Option<GpuAllocationId>, wgpu::TextureView)>,
        uniform: &FoliageUniform,
        (upload, offset): (&wgpu::Buffer, u64),
    ) -> Result<(), WgpuRenderError> {
        let capacity = uniform.blade[3] as u32;
        if capacity == 0 {
            return Err(WgpuRenderError::Capacity("nara_foliage3d_blades"));
        }
        let samples = clipmap.map_or(heights.heights(), |tile| &tile.samples);
        let height_key = self.cache_heightfield(gpu, heights, samples)?;
        let splat_key = if Arc::ptr_eq(heights, splats) {
            height_key
        } else {
            self.cache_heightfield(gpu, splats, splats.heights())?
        };
        let keys = [height_key, splat_key];
        let terrain_splat_key = if let Some(tile) = clipmap
            && let Some(splat) = &tile.material.material_splat
        {
            self.cache_indexed_terrain_splat(gpu, tile.material.entity, splat)?
        } else {
            TerrainSplatKey::Heightfield(height_key)
        };
        let cache_key = (keys, terrain_splat_key);

        let workgroups = uniform.workgroups();
        let limits = Self::blade_limit(gpu.device());
        let capacity = blade_capacity_tier(capacity, limits.blades);
        let side = limits.square_side();
        let max_workgroups = (side * side).div_ceil(CULL_LANES);
        if workgroups > max_workgroups {
            return Err(WgpuRenderError::Capacity("nara_foliage3d_scan"));
        }
        if self
            .scratch
            .as_ref()
            .is_none_or(|scratch| scratch.workgroups < workgroups)
        {
            let buffer = gpu.uploads().create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some("nara_foliage3d_scan"),
                    size: u64::from(max_workgroups) * GROUP_SCAN_SIZE,
                    usage: wgpu::BufferUsages::STORAGE,
                    mapped_at_creation: false,
                },
                Some(&self.budget),
            )?;
            self.scratch = Some(CullScratch {
                workgroups: max_workgroups,
                bindings: bind_buffers(
                    gpu.device(),
                    "nara_foliage3d_scan",
                    &self.scratch_layout,
                    [buffer.get(gpu.gpu_context().epoch())?],
                ),
                buffer,
            });
        }
        if index == self.slots.len() {
            self.slots
                .push(Slot::new(gpu, &self.render_layout, capacity, &self.budget)?);
        }
        let slot = &mut self.slots[index];
        slot.needs_coverage = needs_coverage;
        slot.motion = Some(motion);
        slot.resize_if_needed(gpu, &self.render_layout, capacity, &self.budget)?;
        gpu.uploads().retain_charge(&slot.blades);
        let blades = slot.blades.get(gpu.gpu_context().epoch())?;
        gpu.encoder().copy_buffer_to_buffer(
            upload,
            offset,
            &slot.parameters,
            0,
            size_of::<FoliageUniform>() as u64,
        );
        let (accum_id, accum_view) = match accumulation {
            Some((id, view)) => (*id, view),
            None => (None, &self.accumulation_fallback),
        };
        let hit = slot.cull.iter().position(|page| {
            page.as_ref().is_some_and(|(cached_key, cached_accum, _)| {
                *cached_key == cache_key
                    && *cached_accum == accum_id
                    && cached_accum.is_none_or(GpuAllocationId::is_live)
            })
        });
        let page_index = match hit {
            Some(idx) => idx,
            None => {
                let terrain_splat_buffer = match terrain_splat_key {
                    TerrainSplatKey::Heightfield(key) => &self.fields[&key].splats,
                    TerrainSplatKey::Indexed(entity, _) => {
                        &self.indexed_splats[&entity].record.buffer
                    }
                };
                let group = bind_cull_resources(
                    gpu.device(),
                    "nara_foliage3d_cull",
                    &self.compute_layout,
                    [
                        &slot.parameters,
                        &self.fields[&height_key].heights,
                        &self.fields[&splat_key].splats,
                        blades,
                        &slot.indirect,
                        terrain_splat_buffer,
                    ],
                    accum_view,
                );
                let target = slot
                    .cull
                    .iter()
                    .position(Option::is_none)
                    .unwrap_or_else(|| {
                        let idx = slot.cull_next & 1;
                        slot.cull_next ^= 1;
                        idx
                    });
                slot.cull[target] = Some((cache_key, accum_id, group));
                target
            }
        };
        let (_, _, bindings) = slot.cull[page_index]
            .as_ref()
            .expect("populated foliage cull page");
        let scratch = self.scratch.as_ref().expect("cull scan buffer is resident");
        gpu.uploads().retain_charge(&scratch.buffer);
        gpu.record_scope("world.foliage.cull", |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_foliage3d_cull"),
                timestamp_writes: None,
            });
            pass.set_bind_group(0, &*bindings, &[]);
            pass.set_bind_group(1, &scratch.bindings, &[]);
            for ((pipeline, [x, y, z]), label) in self
                .compute
                .iter()
                .zip([
                    [workgroups, 1, 1],
                    dispatch::dispatch_workgroups_1d(1, FOLIAGE_CULL_3D_CS_SCAN_WORKGROUP_SIZE),
                    [workgroups, 1, 1],
                ])
                .zip([
                    "world.foliage.cull",
                    "world.foliage.scan",
                    "world.foliage.emit",
                ])
            {
                pass.insert_debug_marker(label);
                pass.set_pipeline(pipeline);
                pass.dispatch_workgroups(x, y, z);
            }
        });
        Ok(())
    }

    pub(super) fn plain_count(&self, draws: Range<usize>) -> usize {
        self.slots[draws]
            .iter()
            .filter(|slot| !slot.needs_coverage)
            .count()
    }

    pub(super) fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        draws: Range<usize>,
        color: bool,
        plain_pipeline: Option<&wgpu::RenderPipeline>,
        coverage_pipeline: Option<&wgpu::RenderPipeline>,
    ) {
        // Color passes provide only `plain_pipeline` (handles both plain and multi-species).
        // Depth/Shadow passes bind plain or coverage-discard pipelines per slot without redundant switches.
        // Group 2 binds each slot's exact trail texture and interactor buffer (live-only vs CPU fallback).
        let mut active_coverage: Option<bool> = None;
        let mut active_motion: Option<(MotionGroupKey, usize)> = None;
        for slot in &self.slots[draws] {
            // Only color and shadow maps rasterize cutouts. Discard defeats early Z on tile GPUs.
            let use_coverage = !color && slot.needs_coverage;
            if use_coverage && coverage_pipeline.is_none() {
                continue;
            }
            if active_coverage != Some(use_coverage) {
                let pipeline = if use_coverage {
                    coverage_pipeline.expect("coverage pipeline prepared")
                } else {
                    plain_pipeline.expect("plain pipeline prepared")
                };
                pass.set_pipeline(pipeline);
                active_coverage = Some(use_coverage);
            }
            let (motion_key, motion_parity, motion_group) = slot
                .motion
                .as_ref()
                .expect("prepared foliage slot has motion binding");
            if active_motion != Some((*motion_key, *motion_parity)) {
                pass.set_bind_group(2, motion_group, &[]);
                active_motion = Some((*motion_key, *motion_parity));
            }
            pass.set_bind_group(0, &slot.render, &[]);
            pass.draw_indirect(&slot.indirect, 0);
            pass.draw_indirect(&slot.indirect, INDIRECT_STRIDE);
        }
    }
}

fn bind_cull_resources(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    buffers: [&wgpu::Buffer; 6],
    accumulation_view: &wgpu::TextureView,
) -> wgpu::BindGroup {
    nara_render_core::gpu::GpuContext::create_bind_group(
        device,
        &wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffers[0].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: buffers[1].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: buffers[2].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: buffers[3].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: buffers[4].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: buffers[5].as_entire_binding(),
                },
                texture_entry(6, accumulation_view),
            ],
        },
    )
}

fn bind_buffers<const N: usize>(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::BindGroupLayout,
    buffers: [&wgpu::Buffer; N],
) -> wgpu::BindGroup {
    let entries: [_; N] = std::array::from_fn(|index| wgpu::BindGroupEntry {
        binding: index as u32,
        resource: buffers[index].as_entire_binding(),
    });
    nara_render_core::gpu::GpuContext::create_bind_group(
        device,
        &wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries: &entries,
        },
    )
}
