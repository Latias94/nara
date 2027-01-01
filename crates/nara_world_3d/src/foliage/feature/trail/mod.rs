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
use nara_scene::spatial::is_origin_exempt;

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

mod interactors;
mod pre_visibility;
mod types;
#[cfg(test)]
use interactors::field_vertical_contact;
#[cfg(test)]
use interactors::vertical_contact_weight;
use interactors::{RankedInteractor, collect_trail_interactors};
pub(super) use pre_visibility::FoliageTrailPreVisibility;
pub(super) use types::*;
mod gpu;
mod ring;
pub(super) use gpu::trail_compute_layout_entries;
use gpu::{TrailEncodeTarget, TrailFallbackTexture, TrailGpuState};
pub(super) use gpu::{trail_clamp_sampler, trail_motion_layout_entries};
use ring::*;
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
    device: TrailDeviceState,
}

#[derive(Default)]
struct TrailDeviceState {
    pending_retirements: HashSet<TrailRingKey>,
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
            if let Some(gpu) = self.device.gpu.take() {
                self.previous_budget.park(gpu.epoch, gpu.budget);
            }
            self.reset_plans();
            self.device.pending_retirements.clear();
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
        self.device
            .pending_retirements
            .shrink_to((self.device.pending_retirements.len() * 2).max(64));
    }

    pub(super) fn clear_caches(&mut self) {
        if let Some(gpu) = self.device.gpu.take() {
            self.previous_budget.park(gpu.epoch, gpu.budget);
        }
        self.device = TrailDeviceState::default();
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
            if let Some(gpu) = &mut self.device.gpu {
                gpu.rings.clear();
            }
            self.reset_plans();
            self.device.pending_retirements.clear();
            return;
        }
        self.device.pending_retirements.clear();
        let Some(gpu) = &self.device.gpu else {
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
                self.device.pending_retirements.insert(key);
            }
        }
    }

    pub(super) fn retire_targets(
        &mut self,
        retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool,
    ) {
        let Some(gpu) = &mut self.device.gpu else {
            return;
        };
        gpu.rings.retain(|key, ring| {
            let keep = ring
                .committed
                .stamp
                .is_none_or(|stamp| !retired(ring.committed.target, stamp));
            if !keep {
                self.device.pending_retirements.remove(key);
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
            if let Some(gpu) = &mut self.device.gpu {
                gpu.rings.clear();
            }
            self.device.pending_retirements.clear();
        }
        self.begin_submission(stamp);
        self.trim_scratch();
        self.reset_plans();
        self.interactor_stats = WorldBudgetCount3d::default();
        let limit = nara_render_core::gpu::RenderMemoryPressure::budget(world)
            .resolved_foliage_trail_budget_bytes();
        self.budget_limit = limit;
        if let Some(gpu) = &mut self.device.gpu {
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
                .device
                .gpu
                .as_ref()
                .is_none_or(|gpu| gpu.budget.used() <= limit)
        {
            return;
        }
        self.trail_fields
            .sort_unstable_by_key(|&i| fields[i].surface.entity);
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

            let Some(eye_local) = camera_position(world, view) else {
                continue;
            };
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
                if !world_eye.iter().all(|v| v.is_finite()) {
                    continue;
                }
                let offset = crate::coordinates::WorldCoordResolver::new(
                    frame.world_origin_offset(),
                    key.field_exempt,
                )
                .offset;
                let active = self
                    .device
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
            .device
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
            let Some(eye) = camera_position(world, view) else {
                continue;
            };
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
            let half = i64::from(TRAIL_RESOLUTION / 2);
            let Some(curr_cell) = trail_cell(world_eye, texel_size) else {
                continue;
            };
            let origin_world_xz = [
                (curr_cell[0] - half) as f64 * f64::from(texel_size),
                (curr_cell[1] - half) as f64 * f64::from(texel_size),
            ];

            let existing_snapshot = self
                .device
                .gpu
                .as_ref()
                .and_then(|gpu| gpu.rings.get(&key))
                .filter(|_| !self.device.pending_retirements.contains(&key))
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
                    frame.world_origin_offset(),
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
                        self.device.pending_retirements.insert(key);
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
                self.device.pending_retirements.insert(key);
            }
        }
        if let Some(gpu) = &self.device.gpu
            && (gpu.rings.len() as u64 > limit / RING_BYTES
                || ranked_bytes > self.ring_keys.len() as u64 * RING_BYTES)
        {
            let idle = gpu
                .rings
                .iter()
                .filter(|(key, _)| !self.plans.contains_key(*key))
                .map(|(&key, ring)| (key, ring.usage.last_used_submission));
            retire_idle_rings(
                limit,
                ranked_bytes,
                idle,
                &mut self.device.pending_retirements,
            );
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
            && let Some(gpu) = self.device.gpu.as_ref().filter(|gpu| gpu.epoch == epoch)
        {
            let key = TrailRingKey::for_field(*source, field);
            // Reflections inherit only their exact consumer's current recorded plan.
            if self.plans.contains_key(&key)
                && !self.device.pending_retirements.contains(&key)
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
        if self
            .device
            .fallback
            .as_ref()
            .is_none_or(|fb| fb.epoch != epoch)
        {
            self.device.fallback = Some(TrailFallbackTexture::new(gpu_context)?);
        }
        let fallback = self
            .device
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
        let Some(gpu) = &mut self.device.gpu else {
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
                self.device.pending_retirements.remove(key);
                return false;
            }
            let keep = ring.recording(submission).is_some()
                || frame.views().iter().any(|view| view.id == key.view);
            if !keep {
                self.device.pending_retirements.remove(key);
            }
            keep
        });
    }

    pub(super) fn discard_target(&mut self, frame: &RenderFramePacket) {
        let Some(gpu) = &mut self.device.gpu else {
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
        let Some(gpu) = &mut self.device.gpu else {
            self.device.pending_retirements.clear();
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
                .retain(|key, _| !self.device.pending_retirements.contains(key));
        }
        self.device.pending_retirements.clear();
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
        self.device.gpu.is_some()
    }

    #[cfg(test)]
    pub(super) fn debug_has_fallback_texture(&self) -> bool {
        self.device.fallback.is_some()
    }
}

#[cfg(test)]
mod tests;

fn trail_cell(eye: [f64; 3], texel_size: f32) -> Option<[i64; 2]> {
    if !eye.iter().all(|v| v.is_finite()) {
        return None;
    }
    let half = i64::from(TRAIL_RESOLUTION / 2);
    Some([eye[0], eye[2]].map(|v| {
        ((v / f64::from(texel_size)).floor() as i64).clamp(i64::MIN + half, i64::MAX - half)
    }))
}
