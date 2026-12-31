#[cfg(test)]
use nara_render_core::gpu::RenderMemoryBudget;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use bytemuck::{Pod, Zeroable};
use nara_app::VirtualTime;
use nara_core::{Mat3, Vec2, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage,
    ViewVisibility,
};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId, ViewDimension,
    gpu::{
        GpuAllocationId, GpuByteBudget, GpuContext, GpuEpoch, MeteredAllocation, PassUploads,
        SubmissionPassContext, SubmissionPassPlan, ViewResourceMap, WgpuRenderError,
        create_compute_pipeline,
    },
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::WorldBudgetCount3d;
use nara_scene::{WorldOriginOffset3d, spatial::is_origin_exempt};

use crate::{
    Heightfield3dAsset,
    foliage::foliage_envelope,
    gpu::{
        buffer_layout, camera_position, finite, sampler_layout, storage_image_layout,
        texture_entry, texture_layout,
    },
    interactors::{WorldInteractorSample, world_interactor_samples},
    shader::builtin::{FOLIAGE_TRAIL_3D, FOLIAGE_TRAIL_3D_CS_TRAIL_WORKGROUP_SIZE, dispatch},
};

use super::ExtractedField;

pub(super) const TRAIL_RESOLUTION: u32 = 256;
pub(super) const MAX_TRAIL_INTERACTORS: usize = 256;
const RING_BYTES: u64 = TRAIL_RESOLUTION as u64 * TRAIL_RESOLUTION as u64 * 16;
// exp(-2.995732273553991) == 0.05: reaches 5% residual crush at `trail_recovery_seconds`.
pub(super) const TRAIL_RECOVERY_DECAY_K: f64 = 2.995_732_273_553_991;
// Exceeds IEEE-754 binary16 ULP across [0, 1] (~1/1024) by 4x so long recovery times never stall.
pub(super) const MIN_TRAIL_DECAY_DROP: f64 = 1.0 / 256.0;
const RING_IDLE_SUBMISSIONS: u64 = crate::GpuRetentionPolicy::TRANSIENT.evict_idle_submissions;
const MAX_TRAIL_DT_SECONDS: f64 = 60.0;
const REF_Y_REANCHOR_DISTANCE: f64 = 4096.0;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct TrailUniform {
    grid: [i32; 4],
    params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct TrailInteractor {
    pos_radius: [f32; 4],
    axis_half_height: [f32; 4],
    motion_strength: [f32; 4],
}

const _: () = {
    assert!(size_of::<TrailUniform>() == 32);
    assert!(size_of::<TrailInteractor>() == 48);
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TrailRingKey {
    pub(super) view: RenderViewId,
    pub(super) field: Entity,
    terrain: Option<Entity>,
    field_exempt: bool,
    pub(super) origin_exempt: bool,
}

impl TrailRingKey {
    pub(super) fn for_field(source: TrailViewSource, field: super::ResolvedField<'_>) -> Self {
        Self {
            view: source.view,
            origin_exempt: source.origin_exempt,
            field: field.surface.entity,
            field_exempt: field.surface.origin_exempt,
            terrain: field.terrain.map(|t| t.material.entity),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TrailViewSource {
    pub(super) view: RenderViewId,
    pub(super) origin_exempt: bool,
}

#[derive(Clone)]
pub(super) struct TrailSampleBinding {
    pub(super) view: wgpu::TextureView,
    pub(super) residency: GpuAllocationId,
    pub(super) slot_parity: usize,
    pub(super) origin_world_xz: [f64; 2],
    pub(super) extent_m: f32,
    pub(super) trail_ref_y: f64,
    pub(super) active: bool,
}

mod gpu;
mod ring;
pub(super) use gpu::trail_compute_layout_entries;
use gpu::{TrailEncodeTarget, TrailFallbackTexture, TrailGpuState};
pub(super) use gpu::{trail_clamp_sampler, trail_motion_layout_entries};
use ring::*;
struct RankedInteractor {
    dist_sq: f64,
    entity: Entity,
    row: TrailInteractor,
}

#[derive(Default)]
pub(super) struct FoliageTrailShared {
    previous_budget: crate::gpu::retention::EpochBudget,
    budget_limit: u64,
    storage_unavailable: bool,
    world: Option<WorldId>,
    submission: u64,
    committed_submissions: u64,
    last_stamp: Option<RenderPresentationStamp>,
    finished_submission: Option<u64>,
    plans: HashMap<TrailRingKey, TrailSubmissionPlan>,
    view_sources: HashMap<RenderViewId, TrailViewSource>,
    pending_retirements: HashSet<TrailRingKey>,
    active_target_views: HashSet<(RenderTarget, RenderViewId)>,
    active_samples: Vec<(WorldInteractorSample, bool)>,
    ordered_views: Vec<(RenderViewId, usize, usize)>,
    trail_fields: Vec<usize>,
    ranked_interactors: Vec<RankedInteractor>,
    interactors: Vec<TrailInteractor>,
    ring_keys: Vec<TrailRingKey>,
    decaying: Vec<TrailRingKey>,
    candidates: Vec<(f64, RenderViewId, usize, usize, usize)>,
    extractions_since_trim: u32,
    interactor_stats: WorldBudgetCount3d,
    fallback: Option<TrailFallbackTexture>,
    gpu: Option<TrailGpuState>,
}

impl FoliageTrailShared {
    pub(super) const fn interactor_stats(&self) -> WorldBudgetCount3d {
        self.interactor_stats
    }

    pub(super) fn supports_gpu_trail(&self) -> bool {
        !self.storage_unavailable
    }

    pub(super) fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
    ) {
        self.storage_unavailable = !capabilities.supports_compute_storage_textures();
        if self.storage_unavailable {
            if let Some(gpu) = self.gpu.take() {
                self.previous_budget.park(gpu.epoch, gpu.budget);
            }
            self.reset_plans();
            self.pending_retirements.clear();
        }
    }

    fn reset_plans(&mut self) {
        self.plans.clear();
        self.view_sources.clear();
        self.active_samples.clear();
        self.ordered_views.clear();
        self.trail_fields.clear();
        self.ranked_interactors.clear();
        self.interactors.clear();
        self.ring_keys.clear();
        self.decaying.clear();
        self.candidates.clear();
    }

    // Keep capacity through ordinary fluctuations. After a spike, inspect the previous
    // extraction only once per 120 captures and leave room for twice its workload.
    fn trim_scratch(&mut self) {
        self.extractions_since_trim += 1;
        if self.extractions_since_trim < 120 {
            return;
        }
        self.extractions_since_trim = 0;
        fn trim<T>(used: usize, v: &mut Vec<T>) {
            let keep = used.saturating_mul(2).max(64);
            if v.capacity() > keep.saturating_mul(2) {
                v.shrink_to(keep);
            }
        }
        trim(self.active_samples.len(), &mut self.active_samples);
        trim(self.active_samples.len(), &mut self.ranked_interactors);
        trim(self.ordered_views.len(), &mut self.ordered_views);
        trim(self.trail_fields.len(), &mut self.trail_fields);
        trim(self.interactors.len(), &mut self.interactors);
        trim(self.ring_keys.len(), &mut self.ring_keys);
        trim(self.candidates.len(), &mut self.candidates);
        trim(self.decaying.len(), &mut self.decaying);
        self.plans.shrink_to((self.plans.len() * 2).max(64));
        self.view_sources
            .shrink_to((self.view_sources.len() * 2).max(64));
        self.active_target_views
            .shrink_to((self.active_target_views.len() * 2).max(64));
        self.pending_retirements
            .shrink_to((self.pending_retirements.len() * 2).max(64));
    }

    pub(super) fn clear_caches(&mut self) {
        self.fallback = None;
        if let Some(gpu) = self.gpu.take() {
            self.previous_budget.park(gpu.epoch, gpu.budget);
        }
        self.reset_plans();
        self.active_target_views.clear();
        self.pending_retirements.clear();
        self.interactor_stats = WorldBudgetCount3d::default();
        self.last_stamp = None;
        self.finished_submission = None;
    }

    pub(super) fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.active_target_views.clear();
        if self.world != Some(world.id()) {
            self.world = Some(world.id());
            if let Some(gpu) = &mut self.gpu {
                gpu.rings.clear();
            }
            self.reset_plans();
            self.pending_retirements.clear();
            return;
        }
        self.pending_retirements.clear();
        let Some(gpu) = &self.gpu else {
            return;
        };
        if gpu.rings.is_empty() {
            return;
        }
        let retained_targets = world.get_resource::<nara_render_core::RenderImageTargets>();
        let active_target_views = &mut self.active_target_views;
        if complete {
            active_target_views.extend(frames.iter().flat_map(|frame| {
                let target = frame.temporal_target();
                frame.views().iter().map(move |view| (target, view.id))
            }));
        }
        for (&key, ring) in gpu.rings.iter() {
            let dead_camera = world.get_entity(ring.usage.camera).is_err();
            let dead_field = world.get_entity(key.field).is_err();
            let target_retained = retained_targets
                .is_some_and(|targets| targets.is_retained_target(ring.committed.target));
            let retired_view = complete
                && !target_retained
                && !active_target_views.contains(&(ring.committed.target, key.view));
            if dead_camera || dead_field || retired_view {
                self.pending_retirements.insert(key);
            }
        }
    }

    pub(super) fn retire_targets(
        &mut self,
        retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool,
    ) {
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        gpu.rings.retain(|key, ring| {
            let keep = ring
                .committed
                .stamp
                .is_none_or(|stamp| !retired(ring.committed.target, stamp));
            if !keep {
                self.pending_retirements.remove(key);
            }
            keep
        });
    }

    pub(super) fn begin_submission(&mut self, stamp: Option<RenderPresentationStamp>) {
        let same = match stamp.and_then(|s| s.submission_id) {
            Some(id) => self.last_stamp.and_then(|s| s.submission_id) == Some(id),
            None => self.last_stamp == stamp,
        };
        if !same {
            self.last_stamp = stamp;
            self.submission = self.submission.saturating_add(1);
            self.finished_submission = None;
        }
    }

    pub(super) fn extract_submission(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        fields: &[ExtractedField],
        views: &HashMap<RenderViewId, ViewVisibility>,
        reflections: &HashSet<RenderViewId>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        if self.world != Some(world.id()) {
            self.world = Some(world.id());
            if let Some(gpu) = &mut self.gpu {
                gpu.rings.clear();
            }
            self.pending_retirements.clear();
        }
        self.begin_submission(stamp);
        self.trim_scratch();
        self.reset_plans();
        self.interactor_stats = WorldBudgetCount3d::default();
        let limit = nara_render_core::gpu::RenderMemoryPressure::budget(world)
            .resolved_foliage_trail_budget_bytes();
        self.budget_limit = limit;
        if let Some(gpu) = &mut self.gpu {
            gpu.budget.set_limit(limit);
        }
        if self.storage_unavailable {
            return;
        }
        self.trail_fields.extend(
            fields.iter().enumerate().filter_map(|(i, field)| {
                field.surface.component.settings.trail_enabled.then_some(i)
            }),
        );
        if self.trail_fields.is_empty()
            && self
                .gpu
                .as_ref()
                .is_none_or(|gpu| gpu.budget.used() <= limit)
        {
            return;
        }
        self.trail_fields
            .sort_unstable_by_key(|&i| fields[i].surface.entity);
        let world_origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.active_samples.extend(
            world_interactor_samples(world)
                .filter(|sample| sample.row.velocity_strength[3] > 0.0)
                .map(|sample| (sample, is_origin_exempt(world, sample.entity))),
        );

        // Only keep indices into this extraction. Primary views own independent field rings.
        for (frame_index, frame) in frames.iter().enumerate() {
            self.ordered_views
                .extend(
                    frame
                        .views()
                        .iter()
                        .enumerate()
                        .filter_map(|(index, view)| {
                            (view.dimension() == ViewDimension::ThreeD).then_some((
                                view.id,
                                frame_index,
                                index,
                            ))
                        }),
                );
        }
        self.ordered_views.sort_unstable();
        for &(id, frame_index, index) in &self.ordered_views {
            if reflections.contains(&id) {
                continue;
            }
            let Some(mask) = views.get(&id) else {
                continue;
            };
            let frame = frames[frame_index];
            let view = &frame.views()[index];

            let origin_exempt = is_origin_exempt(world, view.camera_entity);
            self.view_sources.insert(
                view.id,
                TrailViewSource {
                    view: view.id,
                    origin_exempt,
                },
            );

            let eye_local = camera_position(world, view).unwrap_or(Vec3::ZERO);
            for &field_index in &self.trail_fields {
                let field = fields[field_index].resolve(mask);
                if !mask.sees(field.surface.entity, field.layers) {
                    continue;
                }
                let key = TrailRingKey::for_field(self.view_sources[&id], field);
                let world_eye = crate::coordinates::WorldCoordResolver::new(
                    frame.world_origin_offset(),
                    key.field_exempt,
                )
                .absolute(eye_local);
                let offset = crate::coordinates::WorldCoordResolver::new(
                    world_origin.accumulated_offset,
                    key.field_exempt,
                )
                .offset;
                let active = self
                    .gpu
                    .as_ref()
                    .and_then(|gpu| gpu.rings.get(&key))
                    .is_some_and(|ring| ring.committed.remaining_active_seconds > 0.);
                if let Some(distance) = coverage_distance(field, world_eye, offset)
                    .or_else(|| active.then_some(f64::INFINITY))
                {
                    self.candidates
                        .push((distance, id, frame_index, index, field_index));
                }
            }
        }
        // Keep the winning order for a retirement and its subsequent admission.
        let turn = self.committed_submissions as usize / 2;
        let pivot = self
            .ordered_views
            .iter()
            .map(|v| v.0)
            .filter(|id| self.view_sources.contains_key(id))
            .nth(turn % self.view_sources.len().max(1));
        self.candidates.sort_unstable_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| (Some(a.1) < pivot, a.1).cmp(&(Some(b.1) < pivot, b.1)))
                .then(fields[a.4].surface.entity.cmp(&fields[b.4].surface.entity))
        });
        let outstanding = self
            .gpu
            .as_ref()
            .map(|gpu| gpu.budget.used())
            .unwrap_or_else(|| self.previous_budget.outstanding());
        let mut remaining = limit.saturating_sub(outstanding);
        // Rank against the entire budget, including already resident patches. If a
        // better candidate cannot fit at peak, retire the displaced ring on commit
        // and admit its replacement once the submission releases the old charge.
        let mut ranked_bytes = 0;
        for &(distance, id, frame_index, index, field_index) in &self.candidates {
            let frame = frames[frame_index];
            let view = &frame.views()[index];
            let mask = &views[&id];
            let field = fields[field_index].resolve(mask);
            let key = TrailRingKey::for_field(self.view_sources[&id], field);
            let eye = camera_position(world, view).unwrap_or(Vec3::ZERO);
            let world_eye = crate::coordinates::WorldCoordResolver::new(
                frame.world_origin_offset(),
                key.field_exempt,
            )
            .absolute(eye);
            let time = frame
                .captured_time()
                .map(|t| t.virtual_time())
                .or_else(|| world.get_resource::<VirtualTime>().copied())
                .unwrap_or_default();

            if self.plans.contains_key(&key) {
                continue;
            }
            let settings = &field.surface.component.settings;
            let extent_m = finite(settings.trail_extent_m, 48.0).clamp(4.0, 512.0);
            let recovery_seconds = finite(settings.trail_recovery_seconds, 4.5).clamp(0.05, 3600.0);
            let texel_size = extent_m / TRAIL_RESOLUTION as f32;
            let curr_cell = [
                (world_eye[0] / f64::from(texel_size)).floor() as i64,
                (world_eye[2] / f64::from(texel_size)).floor() as i64,
            ];
            let half = i64::from(TRAIL_RESOLUTION / 2);
            let origin_world_xz = [
                (curr_cell[0] - half) as f64 * f64::from(texel_size),
                (curr_cell[1] - half) as f64 * f64::from(texel_size),
            ];

            let existing_snapshot = self
                .gpu
                .as_ref()
                .and_then(|gpu| gpu.rings.get(&key))
                .filter(|_| !self.pending_retirements.contains(&key))
                .map(TrailRing::snapshot);
            // Outside stamping coverage, keep the old world grid anchored while
            // decaying the visible patch. Never scroll its history off the map.
            let (curr_cell, origin_world_xz) = if distance.is_finite() {
                (curr_cell, origin_world_xz)
            } else if let Some(prev) = existing_snapshot {
                let cell = prev.committed_cell;
                (
                    cell,
                    cell.map(|v| (v - half) as f64 * f64::from(texel_size)),
                )
            } else {
                continue;
            };
            let step = plan_ring_step(
                existing_snapshot,
                curr_cell,
                extent_m,
                recovery_seconds,
                time,
                world_eye[1],
            );

            let start = self.interactors.len();
            if step.stamp_live && distance.is_finite() {
                let stats = collect_trail_interactors(
                    &self.active_samples,
                    field,
                    mask.layers(),
                    world_origin.accumulated_offset,
                    field.surface.origin_exempt,
                    origin_world_xz,
                    extent_m,
                    world_eye,
                    step.next_ref_y,
                    &mut self.ranked_interactors,
                    &mut self.interactors,
                );
                self.interactor_stats.record(stats.submitted, 0);
            }
            let interactors = start..self.interactors.len();
            if !interactors.is_empty() {
                if limit.saturating_sub(ranked_bytes) < RING_BYTES {
                    if existing_snapshot.is_some() {
                        self.pending_retirements.insert(key);
                    }
                    self.interactors.truncate(start);
                    continue;
                }
                ranked_bytes += RING_BYTES;
                if existing_snapshot.is_none() {
                    if remaining < RING_BYTES {
                        self.interactors.truncate(start);
                        continue;
                    }
                    remaining = remaining.saturating_sub(RING_BYTES);
                }
                self.interactor_stats.record(0, interactors.len());
                self.ring_keys.push(key);
            } else if existing_snapshot.is_some() {
                self.decaying.push(key);
            }

            self.plans.insert(
                key,
                TrailSubmissionPlan {
                    camera: view.camera_entity,
                    target: frame.temporal_target(),
                    stamp: Some(frame.presentation_stamp()),
                    curr_cell,
                    origin_world_xz,
                    extent_m,
                    texel_size,
                    elapsed: time.elapsed,
                    effective_reset: step.effective_reset,
                    shift: step.shift,
                    decay: step.decay,
                    next_pending_decay_dt: step.next_pending_decay_dt,
                    next_ref_y: step.next_ref_y,
                    recovery_seconds: f64::from(recovery_seconds),
                    interactors,
                },
            );
        }
        for key in self.decaying.drain(..) {
            if limit.saturating_sub(ranked_bytes) >= RING_BYTES {
                ranked_bytes += RING_BYTES;
                self.ring_keys.push(key);
            } else {
                self.plans.remove(&key);
                self.pending_retirements.insert(key);
            }
        }
        if let Some(gpu) = &self.gpu
            && (gpu.rings.len() as u64 > limit / RING_BYTES
                || ranked_bytes > self.ring_keys.len() as u64 * RING_BYTES)
        {
            let idle = gpu
                .rings
                .iter()
                .filter(|(key, _)| !self.plans.contains_key(*key))
                .map(|(&key, ring)| (key, ring.usage.last_used_submission));
            retire_idle_rings(limit, ranked_bytes, idle, &mut self.pending_retirements);
        }

        self.ring_keys.sort_unstable_by_key(|key| {
            (
                key.view,
                key.field,
                key.terrain,
                key.origin_exempt,
                key.field_exempt,
            )
        });

        // Reflection views MUST look up their exact `PbrViewInheritance.consumer` view's trail rings.
        // If absent or retired, leave unmapped so sampling binds the dummy empty trail texture.
        for &(_, frame, index) in &self.ordered_views {
            let view = &frames[frame].views()[index];
            if !reflections.contains(&view.id) {
                continue;
            }
            let Some(inheritance) =
                world.get::<nara_render_3d::PbrViewInheritance>(view.camera_entity)
            else {
                continue;
            };
            let consumer_view = inheritance.consumer;
            if let Some(&source) = self.view_sources.get(&consumer_view)
                && source.view == consumer_view
            {
                self.view_sources.insert(view.id, source);
            }
        }
    }

    pub(super) fn record_pending(
        &mut self,
        target: &mut impl TrailEncodeTarget,
        recorded_by_view: Option<RenderViewId>,
    ) -> Result<(), WgpuRenderError> {
        if self.storage_unavailable
            || !target
                .gpu_context()
                .capabilities()
                .supports_compute_storage_textures()
            || self.ring_keys.is_empty()
        {
            return Ok(());
        }
        let epoch = target.gpu_context().epoch();
        if self.gpu.as_ref().is_none_or(|gpu| gpu.epoch != epoch) {
            nara_render_core::gpu::PipelineTarget::admit_compute(
                target.gpu_context(),
                "foliage trail",
                &[&trail_compute_layout_entries()],
                crate::shader::builtin::FOLIAGE_TRAIL_3D_CS_TRAIL_WORKGROUP_SIZE,
                0,
            )?;
            let state = TrailGpuState::new(
                target,
                self.previous_budget.resume(epoch, self.budget_limit),
            );
            self.gpu = Some(state);
        }
        let submission = self.submission;
        let gpu = self.gpu.as_mut().ok_or(WgpuRenderError::DeviceLost)?;
        gpu.dispatches.clear();
        for index in 0..self.ring_keys.len() {
            let key = self.ring_keys[index];
            let plan = &self.plans[&key];
            let stamp = plan
                .stamp
                .ok_or(WgpuRenderError::InvalidTarget("missing trail stamp"))?;
            let ring = gpu.rings.try_prepare(
                key,
                stamp,
                |_| true,
                || TrailRing::new(target, &gpu.budget, &gpu.compute_layout, plan),
            )?;
            for texture in &ring.textures {
                target.uploads().retain_charge(texture);
            }

            if ring.recording(submission).is_some() {
                continue;
            }

            // Use the single extraction-plan decision so contact Y encoding and GPU sampling
            // share one vertical reference frame. Only force reset if an epoch loss recreated
            // the ring mid-frame, while keeping `plan.next_ref_y` aligned with `plan.interactors`.
            let epoch_recreated = ring.committed.stamp.is_none() && !plan.effective_reset;
            let effective_reset = plan.effective_reset || epoch_recreated;
            let shift = if effective_reset { [0, 0] } else { plan.shift };
            let decay = if epoch_recreated { 1.0 } else { plan.decay };
            let next_pending_decay_dt = if epoch_recreated {
                0.0
            } else {
                plan.next_pending_decay_dt
            };
            let next_ref_y = plan.next_ref_y;
            let remaining_active_seconds = remaining_history(
                ring.committed.remaining_active_seconds / ring.committed.recovery_seconds,
                plan.recovery_seconds,
                decay,
                effective_reset,
                !plan.interactors.is_empty(),
            );

            let mut staged = TrailRingState {
                target: plan.target,
                stamp: plan.stamp,
                elapsed: Some(plan.elapsed),
                pending_decay_dt: next_pending_decay_dt,
                recovery_seconds: plan.recovery_seconds,
                remaining_active_seconds,
                submission,
                recorded_by_view,
                ..ring.committed
            };
            ring.usage.staged_camera = plan.camera;
            // Paused or sub-threshold decay with zero camera shift and no history reset: preserve
            // committed texels verbatim without running a compute pass or flipping parity.
            if !effective_reset && decay == 1.0 && shift == [0, 0] && plan.interactors.is_empty() {
                ring.staged = Some(staged);
                continue;
            }

            let write_slot = 1 - ring.committed.slot;
            let uniform = TrailUniform {
                grid: [
                    shift[0],
                    shift[1],
                    plan.interactors.len() as i32,
                    i32::from(effective_reset),
                ],
                params: [plan.texel_size, decay, plan.extent_m, next_ref_y as f32],
            };
            let uniform_upload = target.upload_buffer(
                "nara_foliage3d_trail_uniform_upload",
                wgpu::BufferUsages::COPY_SRC,
                bytemuck::bytes_of(&uniform),
            )?;
            target.encoder().copy_buffer_to_buffer(
                &uniform_upload,
                0,
                &ring.uniform_buffer,
                0,
                size_of::<TrailUniform>() as u64,
            );
            if !plan.interactors.is_empty() {
                let bytes = bytemuck::cast_slice(&self.interactors[plan.interactors.clone()]);
                let interactor_upload = target.upload_buffer(
                    "nara_foliage3d_trail_interactors_upload",
                    wgpu::BufferUsages::COPY_SRC,
                    bytes,
                )?;
                target.encoder().copy_buffer_to_buffer(
                    &interactor_upload,
                    0,
                    &ring.interactor_buffer,
                    0,
                    bytes.len() as u64,
                );
            }
            gpu.dispatches.push(ring.compute_groups[write_slot].clone());
            staged.slot = write_slot;
            staged.cell = plan.curr_cell;
            staged.origin_world_xz = plan.origin_world_xz;
            staged.extent = plan.extent_m;
            staged.ref_y = next_ref_y;
            ring.staged = Some(staged);
        }
        if !gpu.dispatches.is_empty() {
            let mut pass = target.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_foliage3d_trail"),
                timestamp_writes: None,
            });
            pass.insert_debug_marker("world.foliage.trail");
            pass.set_pipeline(&gpu.pipeline);
            let [x, y, z] = dispatch::dispatch_workgroups_2d(
                [TRAIL_RESOLUTION, TRAIL_RESOLUTION],
                FOLIAGE_TRAIL_3D_CS_TRAIL_WORKGROUP_SIZE,
            );
            for group in gpu.dispatches.drain(..) {
                pass.set_bind_group(0, &group, &[]);
                pass.dispatch_workgroups(x, y, z);
            }
        }
        Ok(())
    }

    pub(super) fn sample_binding_for_field(
        &mut self,
        gpu_context: &mut RenderFeature3dPrepare<'_, '_>,
        view_id: RenderViewId,
        field: super::ResolvedField<'_>,
    ) -> Result<TrailSampleBinding, WgpuRenderError> {
        let epoch = gpu_context.epoch;
        let submission = self.submission;
        if !self.storage_unavailable
            && let Some(source) = self.view_sources.get(&view_id)
            && let Some(gpu) = self.gpu.as_ref().filter(|gpu| gpu.epoch == epoch)
        {
            let key = TrailRingKey::for_field(*source, field);
            // Reflections inherit only their exact consumer's current recorded plan.
            if self.plans.contains_key(&key)
                && !self.pending_retirements.contains(&key)
                && let Some(ring) = gpu.rings.recording(&key)
                && let Some(state) = ring.recording(submission)
            {
                let slot = state.slot;
                return Ok(TrailSampleBinding {
                    view: ring.views[slot].clone(),
                    // Both slots retire together. Parity selects the actual view.
                    residency: ring.textures[0].id(),
                    slot_parity: slot,
                    origin_world_xz: state.origin_world_xz,
                    extent_m: state.extent,
                    trail_ref_y: state.ref_y,
                    active: true,
                });
            }
        }
        if self.fallback.as_ref().is_none_or(|fb| fb.epoch != epoch) {
            self.fallback = Some(TrailFallbackTexture::new(gpu_context)?);
        }
        let fallback = self
            .fallback
            .as_ref()
            .expect("fallback trail texture initialized");
        Ok(TrailSampleBinding {
            view: fallback.view.clone(),
            residency: fallback.texture.id(),
            slot_parity: 0,
            origin_world_xz: [0.0, 0.0],
            extent_m: 0.0,
            trail_ref_y: 0.0,
            active: false,
        })
    }

    pub(super) fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        if !submitted {
            self.discard_target(frame);
            return;
        }
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        let target = frame.temporal_target();
        let dropped_image = frame
            .image_registration()
            .is_some_and(|image| !image.is_live());
        let submission = self.submission;
        if dropped_image {
            for key in &self.ring_keys {
                if let Some(ring) = gpu.rings.get_mut(key)
                    && ring
                        .recording(submission)
                        .is_some_and(|s| s.target == target)
                {
                    ring.usage.finish(None);
                    ring.staged = None;
                }
            }
        }
        gpu.rings.retain(|key, ring| {
            let same_target = ring.committed.target == target
                || ring
                    .recording(submission)
                    .is_some_and(|s| s.target == target);
            if !same_target {
                return true;
            }
            if dropped_image {
                self.pending_retirements.remove(key);
                return false;
            }
            let keep = ring.recording(submission).is_some()
                || frame.views().iter().any(|view| view.id == key.view);
            if !keep {
                self.pending_retirements.remove(key);
            }
            keep
        });
    }

    pub(super) fn discard_target(&mut self, frame: &RenderFramePacket) {
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        let submission = self.submission;
        for key in &self.ring_keys {
            if let Some(ring) = gpu.rings.get_mut(key)
                && ring
                    .recording(submission)
                    .and_then(|s| s.recorded_by_view)
                    .is_some_and(|id| frame.views().iter().any(|v| v.id == id))
            {
                ring.usage.finish(None);
                ring.staged = None;
            }
        }
    }
    pub(super) fn finish_submission(&mut self, submitted: bool) {
        let submission = self.submission;
        if self.finished_submission == Some(submission) {
            return;
        }
        self.finished_submission = Some(submission);
        if submitted {
            self.committed_submissions = self.committed_submissions.saturating_add(1);
        }
        let Some(gpu) = &mut self.gpu else {
            self.pending_retirements.clear();
            return;
        };
        for &key in &self.ring_keys {
            if let Some(stamp) = self.plans[&key].stamp {
                let publish = submitted
                    && gpu
                        .rings
                        .recording(&key)
                        .is_some_and(|ring| ring.recording(submission).is_some());
                gpu.rings.finish(key, stamp, publish);
            }
        }
        for ring in gpu.rings.values_mut() {
            if ring.recording(submission).is_some() {
                ring.usage
                    .finish(submitted.then_some(self.committed_submissions));
                if let Some(state) = ring.staged.take().filter(|_| submitted) {
                    ring.committed = state;
                }
            }
        }
        if submitted {
            gpu.rings
                .retain(|key, _| !self.pending_retirements.contains(key));
        }
        self.pending_retirements.clear();
        gpu.rings.retain(|_, ring| {
            ring.committed.stamp.is_some()
                && ring.committed.remaining_active_seconds > 0.
                && ring.usage.retained(self.committed_submissions)
        });
    }

    #[cfg(test)]
    pub(super) fn debug_plan_interactor_count(&self, key: &TrailRingKey) -> Option<usize> {
        self.plans.get(key).map(|plan| plan.interactors.len())
    }

    #[cfg(test)]
    pub(super) fn debug_plan_extent(&self, key: &TrailRingKey) -> Option<f32> {
        self.plans.get(key).map(|plan| plan.extent_m)
    }

    #[cfg(test)]
    pub(super) fn debug_plan_decay(&self, key: &TrailRingKey) -> Option<f32> {
        self.plans.get(key).map(|plan| plan.decay)
    }

    #[cfg(test)]
    pub(super) fn debug_plan_ref_y(&self, key: &TrailRingKey) -> Option<f64> {
        self.plans.get(key).map(|plan| plan.next_ref_y)
    }

    #[cfg(test)]
    pub(super) fn debug_view_source(&self, view_id: RenderViewId) -> Option<TrailViewSource> {
        self.view_sources.get(&view_id).copied()
    }

    #[cfg(test)]
    pub(super) fn debug_has_compute_gpu(&self) -> bool {
        self.gpu.is_some()
    }

    #[cfg(test)]
    pub(super) fn debug_has_fallback_texture(&self) -> bool {
        self.fallback.is_some()
    }
}

/// Private submission-level `PreVisibility` producer for the persistent foliage trail ring buffer.
/// Ensures CSM Shadow, Depth Prepass, and Color all sample the exact same trail generation.
pub(super) struct FoliageTrailPreVisibility {
    shared: Arc<crate::gpu::CacheSlot<FoliageTrailShared>>,
}

impl FoliageTrailPreVisibility {
    pub(super) fn new(shared: Arc<crate::gpu::CacheSlot<FoliageTrailShared>>) -> Self {
        Self { shared }
    }
}

impl RenderFeature3d for FoliageTrailPreVisibility {
    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.shared.checkout().prepare_device(capabilities);
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        self.shared
            .checkout()
            .begin_frame_extraction(world, frames, complete);
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.shared.checkout().finish_target(frame, submitted);
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        self.shared.checkout().retire_targets(retired);
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
    }

    fn plan_pre_visibility(
        &self,
        _pass: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn record_pre_visibility(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.shared.checkout().record_pending(gpu, None)
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.shared.checkout().finish_submission(submitted);
    }

    fn clear_caches(&mut self) {
        self.shared.checkout().clear_caches();
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_trail_interactors(
    samples: &[(WorldInteractorSample, bool)],
    field: super::ResolvedField<'_>,
    view_layers: RenderLayers,
    world_origin_offset: [f64; 3],
    field_exempt: bool,
    origin_world_xz: [f64; 2],
    extent_m: f32,
    world_eye: [f64; 3],
    trail_ref_y: f64,
    ranked: &mut Vec<RankedInteractor>,
    output: &mut Vec<TrailInteractor>,
) -> WorldBudgetCount3d {
    ranked.clear();
    let extent_f64 = f64::from(extent_m);
    let field_offset = if field_exempt {
        [0.0; 3]
    } else {
        world_origin_offset
    };

    for &(sample, exempt) in samples {
        if !sample.eligible(super::interaction_layers(view_layers, field.layers)) {
            continue;
        }
        let row = sample.row;
        let center_local = Vec3::from_slice(&row.position_radius);
        let radius = row.position_radius[3].max(0.0);
        let axis = Vec3::from_slice(&row.axis_half_height);
        let half_height = row.axis_half_height[3].max(0.0);
        let falloff = row.params[0].max(0.0);
        let strength = row.velocity_strength[3].clamp(0.0, 1.0);
        if !center_local.is_finite()
            || !axis.is_finite()
            || !radius.is_finite()
            || !half_height.is_finite()
            || !falloff.is_finite()
            || strength <= 0.0
        {
            continue;
        }

        let offset = if exempt {
            [0.0; 3]
        } else {
            world_origin_offset
        };
        let abs_x = f64::from(center_local.x) + offset[0];
        let abs_z = f64::from(center_local.z) + offset[2];
        let horiz_reach =
            f64::from(radius + falloff + Vec2::new(axis.x, axis.z).length() * half_height);
        let rel_x = abs_x - origin_world_xz[0];
        let rel_z = abs_z - origin_world_xz[1];
        if rel_x + horiz_reach < 0.0
            || rel_x - horiz_reach > extent_f64
            || rel_z + horiz_reach < 0.0
            || rel_z - horiz_reach > extent_f64
        {
            continue;
        }

        // Filter against this field's XZ footprint and exact surface height + max blade height
        // so elevated bridges/flyers never crush grass.
        // Keep same-domain contacts local to avoid precision loss at large world offsets.
        let center_in_field = if exempt == field_exempt {
            center_local
        } else {
            Vec3::new(
                (abs_x - field_offset[0]) as f32,
                (f64::from(center_local.y) + offset[1] - field_offset[1]) as f32,
                (abs_z - field_offset[2]) as f32,
            )
        };
        let Some((vertical_weight, ground_scene_y)) =
            field_vertical_contact(field, center_in_field, axis, half_height, radius, falloff)
        else {
            continue;
        };
        if vertical_weight <= 0.0 {
            continue;
        }

        let ground_abs_y = f64::from(ground_scene_y) + field_offset[1];
        let dx = abs_x - world_eye[0];
        let dz = abs_z - world_eye[2];
        ranked.push(RankedInteractor {
            dist_sq: dx * dx + dz * dz,
            entity: sample.entity,
            row: TrailInteractor {
                pos_radius: [
                    rel_x as f32,
                    (ground_abs_y - trail_ref_y) as f32,
                    rel_z as f32,
                    radius,
                ],
                axis_half_height: [axis.x, axis.y, axis.z, half_height],
                motion_strength: [
                    row.velocity_strength[0],
                    row.velocity_strength[2],
                    strength * vertical_weight,
                    falloff.max(1.0e-4),
                ],
            },
        });
    }

    let submitted = ranked.len();
    let cmp = |a: &RankedInteractor, b: &RankedInteractor| {
        a.dist_sq
            .total_cmp(&b.dist_sq)
            .then_with(|| a.entity.cmp(&b.entity))
    };
    if submitted > MAX_TRAIL_INTERACTORS {
        ranked.select_nth_unstable_by(MAX_TRAIL_INTERACTORS, cmp);
        ranked.truncate(MAX_TRAIL_INTERACTORS);
    }
    ranked.sort_unstable_by(cmp);
    let applied = ranked.len();
    output.extend(ranked.drain(..).map(|entry| entry.row));
    WorldBudgetCount3d::new(submitted, applied)
}

fn field_vertical_contact(
    field: super::ResolvedField<'_>,
    center: Vec3,
    axis: Vec3,
    half_height: f32,
    radius: f32,
    falloff: f32,
) -> Option<(f32, f32)> {
    let heightfield: &Heightfield3dAsset = field
        .terrain
        .map_or(&field.surface.component.heightfield, |clipmap| {
            &clipmap.heightfield
        });
    let half_size = heightfield.size() * 0.5;
    let settings = &field.surface.component.settings;
    let env = foliage_envelope(settings);
    let min_h = finite(settings.blade_height_min, 0.38).clamp(0.01, 64.0);
    let max_blade_height =
        finite(settings.blade_height_max, 0.85).clamp(min_h, 64.0) * env.max_height_mul;

    let reach = radius + falloff + half_height;
    let local_mat = Mat3::from(field.surface.local_from_world.matrix3);
    let local_reach_x = local_mat.row(0).length() * reach;
    let local_reach_z = local_mat.row(2).length() * reach;
    let local_center = field.surface.local_from_world.transform_point3(center);
    if local_center.x.abs() > half_size.x + local_reach_x
        || local_center.z.abs() > half_size.y + local_reach_z
    {
        return None;
    }

    // Sample center and capsule endpoints clamped into the heightfield footprint so tilted
    // capsules overlapping the field edge still find their closest surface height.
    let probe_points = if half_height > 1.0e-4 {
        [
            center,
            center - axis * half_height,
            center + axis * half_height,
        ]
    } else {
        [center, center, center]
    };

    let capsule_bottom = center.y - axis.y.abs() * half_height - radius;
    let capsule_top = center.y + axis.y.abs() * half_height + radius;
    let mut best: Option<(f32, f32)> = None;
    let probe_count = if half_height > 1.0e-4 { 3 } else { 1 };
    for &probe in &probe_points[..probe_count] {
        let lp = field.surface.local_from_world.transform_point3(probe);
        let cx = lp.x.clamp(-half_size.x, half_size.x);
        let cz = lp.z.clamp(-half_size.y, half_size.y);
        let Some(local_y) = heightfield.sample_height(cx, cz) else {
            continue;
        };
        let world_ground = field
            .surface
            .world_from_local
            .transform_point3(Vec3::new(cx, local_y, cz));
        let ground_y = world_ground.y;
        let blade_top_y = ground_y + max_blade_height;
        let weight =
            vertical_contact_weight(capsule_bottom, capsule_top, ground_y, blade_top_y, falloff);
        if weight > best.map_or(0.0, |(w, _)| w) {
            best = Some((weight, ground_y));
        }
    }
    best
}

pub(super) fn vertical_contact_weight(
    capsule_bottom: f32,
    capsule_top: f32,
    ground_y: f32,
    blade_top_y: f32,
    falloff: f32,
) -> f32 {
    let gap = if capsule_bottom > blade_top_y {
        capsule_bottom - blade_top_y
    } else if capsule_top < ground_y {
        ground_y - capsule_top
    } else {
        0.0
    };
    if gap <= 0.0 {
        return 1.0;
    }
    let f = falloff.max(1.0e-4);
    if gap >= f {
        return 0.0;
    }
    let t = (gap / f).clamp(0.0, 1.0);
    1.0 - t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests;
