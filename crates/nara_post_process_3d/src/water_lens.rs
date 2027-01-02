//! Display-space split-screen waterline meniscus and wet-lens emergence post-process pass.
//!
//! Runs at [`nara_render_core::gpu::PostProcessStage::AfterView`] in [`RenderDomain::Display`]
//! with zero scratch textures, zero forced depth resolves, and transactional state commits via
//! [`WaterLensCommits`]. Completely skipped (`empty view_scope`) when dry with `wetness == 0`
//! or when fully submerged.

use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use bytemuck::{Pod, Zeroable};
use nara_core::{Vec2, Vec3};
use nara_ecs::{
    Entity, World,
    bevy_ecs::{change_detection::Tick, world::WorldId},
};
use nara_render_3d::{FeatureDescriptor, RenderFeature3d, RenderFeature3dStage};
use nara_render_core::{
    PostProcessMode, RenderFramePacket, RenderFrameSourceGeneration, RenderPresentationStamp,
    RenderTarget, RenderViewId, ViewDimension,
    gpu::{
        GpuContext, GraphPass, PooledTextureDescriptor, RenderBudgetPreset, RenderDomain,
        RenderPassContext, ResidencyBindGroupCache, ResolvedRenderConfig, WgpuRenderError,
        post_process::{
            HDR_SCENE_FORMAT, PostProcessInvocation, PostProcessPass, PostProcessViewScope,
            PreparedViews,
        },
    },
};
use nara_render_data::{CameraCut3d, HdrSettings};
use nara_render_data_3d::{
    CameraLightingCut3d, CameraWaterlineEvaluator, PlanarReflectionGuard, SubmersionState3d,
    WaterLensSettings3d, WaterlineProbeView, WaterlineProfile3d,
};
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{is_origin_exempt, wind3d::EnvironmentSnapshot3d},
};

const TELEPORT_RESET_DIST_M: f64 = 25.0;
const WETNESS_EPSILON: f32 = 1e-3;
const MAX_BACKUP_STAMPS_PER_TARGET: usize = 16;

/// Optional world resource counting bind groups created by [`WaterLensPass3d`].
#[derive(nara_ecs::Resource, Default, Clone)]
pub struct WaterLensBindingStats(Arc<AtomicU64>);

impl WaterLensBindingStats {
    #[must_use]
    pub fn created(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WaterLensUniform {
    display_region: nara_render_core::gpu::RegionUniform,
    meniscus: [f32; 4],
    wet_lens: [f32; 4],
    camera_axes: [f32; 4],
    flags: [f32; 4],
    optics: [f32; 4],
    sun_glint: [f32; 4],
    waterline_phi: [[f32; 4]; 16],
}

const _: () = {
    use std::mem::offset_of;
    assert!(size_of::<WaterLensUniform>() == 384);
    assert!(offset_of!(WaterLensUniform, display_region) == 0);
    assert!(offset_of!(WaterLensUniform, meniscus) == 32);
    assert!(offset_of!(WaterLensUniform, wet_lens) == 48);
    assert!(offset_of!(WaterLensUniform, camera_axes) == 64);
    assert!(offset_of!(WaterLensUniform, flags) == 80);
    assert!(offset_of!(WaterLensUniform, optics) == 96);
    assert!(offset_of!(WaterLensUniform, sun_glint) == 112);
    assert!(offset_of!(WaterLensUniform, waterline_phi) == 128);
};

/// Committed per-view wet-lens temporal state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WetLensViewState {
    pub wetness: f32,
    pub emerge_time: f32,
    pub was_submerged: bool,
    pub world_id: WorldId,
    pub camera: Entity,
    pub last_world_pos: [f64; 3],
    pub last_cut_rev: Option<u64>,
    pub last_lighting_cut_rev: Option<u64>,
    pub last_elapsed: f64,
    pub last_stamp: Option<RenderPresentationStamp>,
}

/// Inputs for one step of [`WetLensTracker::evaluate`].
#[derive(Clone, Copy, Debug)]
pub struct WetLensStepInput {
    pub world_id: WorldId,
    pub camera: Entity,
    pub submersion: SubmersionState3d,
    pub world_pos: [f64; 3],
    pub elapsed: f64,
    pub cut_rev: Option<u64>,
    pub lighting_cut_rev: Option<u64>,
    pub reset_geometry: bool,
    pub reset_lighting: bool,
    pub settings: WaterLensSettings3d,
    pub compact_budget: bool,
    pub explicit_settings: bool,
}

#[derive(Clone, Copy)]
struct StagedWetLens {
    target: RenderTarget,
    stamp: RenderPresentationStamp,
    view_id: RenderViewId,
    next: WetLensViewState,
}

#[derive(Clone, Copy)]
struct CommittedBackup {
    view_id: RenderViewId,
    previous: Option<WetLensViewState>,
    inserted: bool,
}

/// Pure transactional wet-lens tracker shared between [`WaterLensPass3d`] and [`WaterLensCommits`].
#[derive(Default)]
pub struct WetLensTracker {
    committed: HashMap<(RenderTarget, RenderViewId), WetLensViewState>,
    staged: Vec<StagedWetLens>,
    backups: HashMap<(RenderTarget, RenderPresentationStamp), Vec<CommittedBackup>>,
    backup_order: HashMap<RenderTarget, VecDeque<RenderPresentationStamp>>,
}

impl WetLensTracker {
    /// Computes the next wet-lens state for `(target, view_id)` without mutating committed state.
    #[must_use]
    pub fn evaluate(
        &self,
        target: RenderTarget,
        view_id: RenderViewId,
        input: WetLensStepInput,
    ) -> WetLensViewState {
        let settings = input.settings.sanitized();
        let wet_allowed = settings.enabled
            && settings.wet_lens_enabled
            && (!input.compact_budget || input.explicit_settings);

        let prev = self.committed.get(&(target, view_id)).copied();
        let hard_reset = !wet_allowed
            || input.reset_geometry
            || input.reset_lighting
            || prev.is_none_or(|p| {
                p.world_id != input.world_id
                    || p.camera != input.camera
                    || p.last_cut_rev != input.cut_rev
                    || p.last_lighting_cut_rev != input.lighting_cut_rev
                    || distance_f64(p.last_world_pos, input.world_pos) > TELEPORT_RESET_DIST_M
            });

        let (wetness, emerge_time, was_submerged) = if !wet_allowed {
            (0.0, 0.0, false)
        } else if hard_reset {
            match input.submersion {
                SubmersionState3d::FullySubmerged => (1.0, 0.0, true),
                SubmersionState3d::Straddling => (1.0, 0.0, true),
                SubmersionState3d::Dry => (0.0, 0.0, false),
            }
        } else {
            let p = prev.unwrap();
            let dur = settings.wet_lens_duration_s.max(0.25);
            let dt = (input.elapsed - p.last_elapsed).clamp(0.0, f64::from(dur)) as f32;
            match input.submersion {
                SubmersionState3d::FullySubmerged | SubmersionState3d::Straddling => {
                    (1.0, 0.0, true)
                }
                SubmersionState3d::Dry => {
                    if p.was_submerged || p.wetness > WETNESS_EPSILON {
                        let next_emerge = p.emerge_time + dt;
                        if next_emerge >= dur {
                            (0.0, 0.0, false)
                        } else {
                            // Smooth exponential evaporation reaching 0 cleanly at `dur`.
                            let frac = (next_emerge / dur).clamp(0.0, 1.0);
                            let w = (-frac * 3.5).exp() * (1.0 - frac * frac);
                            if w < WETNESS_EPSILON {
                                (0.0, 0.0, false)
                            } else {
                                (w.clamp(0.0, 1.0), next_emerge, false)
                            }
                        }
                    } else {
                        (0.0, 0.0, false)
                    }
                }
            }
        };

        WetLensViewState {
            wetness,
            emerge_time,
            was_submerged,
            world_id: input.world_id,
            camera: input.camera,
            last_world_pos: input.world_pos,
            last_cut_rev: input.cut_rev,
            last_lighting_cut_rev: input.lighting_cut_rev,
            last_elapsed: input.elapsed,
            last_stamp: None,
        }
    }

    pub fn stage(
        &mut self,
        target: RenderTarget,
        stamp: RenderPresentationStamp,
        view_id: RenderViewId,
        mut next: WetLensViewState,
    ) {
        next.last_stamp = Some(stamp);
        if let Some(existing) = self
            .staged
            .iter_mut()
            .find(|s| s.target == target && s.stamp == stamp && s.view_id == view_id)
        {
            existing.next = next;
        } else {
            self.staged.push(StagedWetLens {
                target,
                stamp,
                view_id,
                next,
            });
        }
    }

    pub fn finish_target(
        &mut self,
        target: RenderTarget,
        stamp: RenderPresentationStamp,
        submitted: bool,
    ) {
        // P1-11: Failed submissions immediately discard staged entries. Successful submissions
        // hold staged entries until `finish_target_publication` confirms visibility/publication.
        if !submitted {
            self.staged
                .retain(|s| !(s.target == target && s.stamp == stamp));
        }
    }

    pub fn finish_target_publication(
        &mut self,
        target: RenderTarget,
        stamp: RenderPresentationStamp,
        published: bool,
    ) {
        let mut i = 0;
        let mut recorded_backup = false;
        while i < self.staged.len() {
            if self.staged[i].target == target && self.staged[i].stamp == stamp {
                let entry = self.staged.swap_remove(i);
                if published {
                    let key = (entry.target, entry.view_id);
                    let previous = self.committed.get(&key).copied();
                    let inserted = entry.next.wetness > WETNESS_EPSILON || entry.next.was_submerged;
                    let list = self.backups.entry((target, stamp)).or_default();
                    if let Some(existing) = list.iter_mut().find(|b| b.view_id == entry.view_id) {
                        existing.inserted = inserted;
                    } else {
                        list.push(CommittedBackup {
                            view_id: entry.view_id,
                            previous,
                            inserted,
                        });
                    }
                    recorded_backup = true;
                    // P2-10: Keep committed map bounded — remove dry zero-wetness views instead
                    // of accumulating every dry RenderViewId forever across camera churn.
                    if inserted {
                        self.committed.insert(key, entry.next);
                    } else {
                        self.committed.remove(&key);
                    }
                }
            } else {
                i += 1;
            }
        }
        if recorded_backup {
            let queue = self.backup_order.entry(target).or_default();
            if !queue.contains(&stamp) {
                queue.push_back(stamp);
                while queue.len() > MAX_BACKUP_STAMPS_PER_TARGET {
                    if let Some(oldest) = queue.pop_front() {
                        self.backups.remove(&(target, oldest));
                    }
                }
            }
        }
    }

    /// Rolls back staged or already-published state for a discarded swapchain presentation so
    /// unpresented wetness never leaks onto the next dry frame.
    pub fn discard_presentation(&mut self, target: RenderTarget, stamp: RenderPresentationStamp) {
        self.staged
            .retain(|s| !(s.target == target && s.stamp == stamp));
        let subsequent: Vec<RenderPresentationStamp> =
            if let Some(queue) = self.backup_order.get_mut(&target) {
                if let Some(pos) = queue.iter().position(|&s| s == stamp) {
                    let tail = queue.iter().skip(pos + 1).copied().collect();
                    queue.remove(pos);
                    if queue.is_empty() {
                        self.backup_order.remove(&target);
                    }
                    tail
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
        let Some(entries) = self.backups.remove(&(target, stamp)) else {
            return;
        };
        for backup in entries {
            let key = (target, backup.view_id);
            let mut patched_newer = false;
            for &next_stamp in &subsequent {
                if let Some(next_list) = self.backups.get_mut(&(target, next_stamp))
                    && let Some(next_backup) =
                        next_list.iter_mut().find(|b| b.view_id == backup.view_id)
                {
                    next_backup.previous = backup.previous;
                    patched_newer = true;
                    break;
                }
            }
            if patched_newer {
                continue;
            }
            let matches_current = if backup.inserted {
                self.committed
                    .get(&key)
                    .is_some_and(|state| state.last_stamp == Some(stamp))
            } else {
                !self.committed.contains_key(&key)
            };
            if matches_current {
                if let Some(prev) = backup.previous {
                    self.committed.insert(key, prev);
                } else {
                    self.committed.remove(&key);
                }
            }
        }
    }

    pub fn prune_stale_views(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        if !complete {
            return;
        }
        let world_id = world.id();
        self.committed.retain(|&(target, view_id), state| {
            state.world_id == world_id
                && world.get_entity(state.camera).is_ok()
                && frames.iter().any(|frame| {
                    frame.temporal_target() == target
                        && frame.views().iter().any(|v| v.id == view_id)
                })
        });
        self.backups
            .retain(|&(target, _), _| frames.iter().any(|frame| frame.temporal_target() == target));
        self.backup_order.retain(|&target, queue| {
            queue.retain(|&stamp| self.backups.contains_key(&(target, stamp)));
            !queue.is_empty()
        });
    }

    pub fn discard_unsubmitted(&mut self) {
        self.staged.clear();
    }

    pub fn retire_targets(
        &mut self,
        retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool,
    ) {
        self.staged.retain(|s| !retired(s.target, s.stamp));
        self.committed.retain(|&(target, _), state| {
            state.last_stamp.is_none_or(|stamp| !retired(target, stamp))
        });
        self.backups
            .retain(|&(target, stamp), _| !retired(target, stamp));
        self.backup_order.retain(|&target, queue| {
            queue.retain(|&stamp| !retired(target, stamp));
            !queue.is_empty()
        });
    }

    #[must_use]
    pub fn current(&self, target: RenderTarget, view_id: RenderViewId) -> Option<WetLensViewState> {
        self.committed.get(&(target, view_id)).copied()
    }

    #[cfg(test)]
    fn staged_len(&self) -> usize {
        self.staged.len()
    }
}

fn distance_f64(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Passive render feature paired with [`WaterLensPass3d`] to commit wet-lens temporal
/// state transactionally in [`RenderFeature3d::finish_target`].
#[derive(Default, Clone)]
pub(crate) struct WaterLensCommits {
    tracker: Arc<Mutex<WetLensTracker>>,
}

impl RenderFeature3d for WaterLensCommits {
    fn name(&self) -> &'static str {
        "3d.post.water_lens_commits"
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    }

    fn is_active_for_view(&self, _: &nara_render_core::ExtractedView) -> bool {
        false
    }

    fn begin_frame_extraction(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        let mut tracker = lock(&self.tracker);
        tracker.discard_unsubmitted();
        tracker.prune_stale_views(world, frames, complete);
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        if !submitted {
            lock(&self.tracker).discard_unsubmitted();
        }
    }

    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let live = frame.image_registration().is_none_or(|r| r.is_live());
        lock(&self.tracker).finish_target(
            frame.temporal_target(),
            frame.presentation_stamp(),
            submitted && live,
        );
    }

    fn finish_target_publication(&mut self, frame: &RenderFramePacket, published: bool) {
        let live = frame.image_registration().is_none_or(|r| r.is_live());
        lock(&self.tracker).finish_target_publication(
            frame.temporal_target(),
            frame.presentation_stamp(),
            published && live,
        );
    }

    fn discard_presentation(&mut self, target: RenderTarget, stamp: RenderPresentationStamp) {
        lock(&self.tracker).discard_presentation(target, stamp);
    }

    fn retire_targets(&mut self, retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool) {
        lock(&self.tracker).retire_targets(retired);
    }
}

#[derive(Clone)]
struct PreparedWaterLens {
    profile: WaterlineProfile3d,
    settings: WaterLensSettings3d,
    compact_budget: bool,
    explicit_settings: bool,
    target: RenderTarget,
    stamp: RenderPresentationStamp,
    world_id: WorldId,
    camera: Entity,
    world_pos: [f64; 3],
    elapsed: f64,
    cut_rev: Option<u64>,
    lighting_cut_rev: Option<u64>,
    pre_exposure: f32,
    stats: Option<WaterLensBindingStats>,
}

struct WaterLensGpu {
    device: wgpu::Device,
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    uniform: wgpu::Buffer,
    groups: ResidencyBindGroupCache<[wgpu::TextureView; 1]>,
}

impl WaterLensGpu {
    fn new(device: &wgpu::Device) -> Self {
        let entries = water_lens_layout_entries();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_water_lens_layout"),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_water_lens_pipeline_layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_water_lens"),
            source: wgpu::ShaderSource::Wgsl(crate::builtin::WATER_LENS().into()),
        });
        let pipeline = nara_render_core::gpu::GpuContext::create_render_pipeline(
            device,
            &wgpu::RenderPipelineDescriptor {
                label: Some("nara_water_lens"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: HDR_SCENE_FORMAT,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            },
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_water_lens_clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_water_lens_uniform"),
            size: size_of::<WaterLensUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            device: device.clone(),
            layout,
            pipeline,
            sampler,
            uniform,
            groups: ResidencyBindGroupCache::rotating(8),
        }
    }
}

fn water_lens_layout_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<WaterLensUniform>() as u64),
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        },
    ]
}

type ProbeCacheKey = (
    RenderTarget,
    RenderTarget,
    RenderTarget,
    RenderFrameSourceGeneration,
    u64,
    RenderViewId,
    Entity,
);
type ProbeCacheSample = (WaterlineProfile3d, [f64; 3], f64);

#[derive(Default)]
struct WaterlineProbeCache {
    evaluator: CameraWaterlineEvaluator,
    captured: Option<(WorldId, Tick, u64)>,
    origin_offset: [f64; 3],
    probes: HashMap<ProbeCacheKey, Option<ProbeCacheSample>>,
    #[cfg(test)]
    capture_count: u64,
    #[cfg(test)]
    probe_count: u64,
}

impl WaterlineProbeCache {
    fn clear_planning(&mut self) {
        self.captured = None;
        self.probes.clear();
    }
}

/// Renders the curved waterline meniscus while straddling a water surface and wet-lens
/// droplets/rivulets upon emerging into air. Runs in Display space (`D`) with zero scratch
/// textures and zero forced depth resolves.
///
/// Construct via [`crate::install_post_process_3d`] so the paired transactional history committer
/// (`WaterLensCommits`) is registered on `Gpu3dPass`.
pub struct WaterLensPass3d {
    commits: WaterLensCommits,
    probe_cache: Mutex<WaterlineProbeCache>,
    prepared: PreparedViews<PreparedWaterLens>,
    gpu: Option<WaterLensGpu>,
}

impl WaterLensPass3d {
    pub(crate) fn new(commits: WaterLensCommits) -> Self {
        Self {
            commits,
            probe_cache: Mutex::new(WaterlineProbeCache::default()),
            prepared: PreparedViews::new(),
            gpu: None,
        }
    }

    fn resolve_settings(world: &World, camera: Entity) -> (WaterLensSettings3d, bool) {
        if let Some(&settings) = world.get::<WaterLensSettings3d>(camera) {
            (settings, true)
        } else {
            (WaterLensSettings3d::default(), false)
        }
    }

    /// Matches `Gpu3dPass`'s exact scene pre-exposure (`AutoExposure3d` active only when
    /// `enabled && debug == None && post_process_mode == Inherit`; otherwise `camera.exposure.exp2()`).
    fn scene_pre_exposure(
        world: &World,
        camera: Entity,
        post_process_mode: PostProcessMode,
    ) -> f32 {
        let debug = world
            .get::<nara_render_3d::RenderDebugView3d>(camera)
            .copied()
            .unwrap_or_default();
        let auto_exposure_active = world
            .get::<nara_render_3d::AutoExposure3d>(camera)
            .is_some_and(|settings| {
                debug == nara_render_3d::RenderDebugView3d::None
                    && settings.enabled
                    && post_process_mode == PostProcessMode::Inherit
            });
        if auto_exposure_active {
            return 1.0;
        }
        world
            .get::<nara_render_data::Camera>(camera)
            .and_then(nara_render_data::Camera::pbr)
            .map_or(1.0, |pbr| {
                if pbr.exposure.is_finite() {
                    pbr.exposure.clamp(-32.0, 32.0).exp2()
                } else {
                    1.0
                }
            })
    }

    fn probe_view(
        &self,
        world: &World,
        frame: &RenderFramePacket,
        view: &nara_render_core::ExtractedView,
    ) -> Option<(WaterlineProfile3d, [f64; 3], f64)> {
        if view.dimension() != ViewDimension::ThreeD
            || world
                .get::<PlanarReflectionGuard>(view.camera_entity)
                .is_some()
        {
            return None;
        }
        let elapsed = nara_render_core::water_elapsed_from_time(world, frame.captured_time());
        let capture_key = (world.id(), world.read_change_tick(), elapsed.to_bits());
        let key = (
            frame.temporal_target(),
            frame.logical_target(),
            frame.target().logical_id(),
            frame.source_generation(),
            frame.frame_index(),
            view.id,
            view.camera_entity,
        );
        let mut cache = lock(&self.probe_cache);
        if cache.captured != Some(capture_key) {
            cache.probes.clear();
            let env = EnvironmentSnapshot3d::capture(world);
            cache.evaluator.capture(world, env, elapsed);
            cache.origin_offset = world
                .get_resource::<WorldOriginOffset3d>()
                .map_or([0.0; 3], |o| o.accumulated_offset);
            cache.captured = Some(capture_key);
            #[cfg(test)]
            {
                cache.capture_count += 1;
            }
        }
        if let Some(&cached) = cache.probes.get(&key) {
            return cached;
        }
        let Some(mapping) = view.mapping_3d() else {
            cache.probes.insert(key, None);
            return None;
        };
        let Some(eye) = mapping
            .camera_world_position()
            .or_else(|| mapping.ray(Vec2::ZERO).map(|r| r.origin()))
        else {
            cache.probes.insert(key, None);
            return None;
        };
        let Some(forward) = mapping
            .world_to_view_normal_matrix()
            .map(|basis| -basis.transpose().z_axis)
            .or_else(|| mapping.ray(Vec2::ZERO).map(|r| r.direction()))
            .map(|v| v.normalize_or(Vec3::NEG_Z))
        else {
            cache.probes.insert(key, None);
            return None;
        };
        let origin_camera = world
            .get::<nara_render_3d::PbrViewInheritance>(view.camera_entity)
            .map_or(view.camera_entity, |parent| parent.camera);
        let cam_offset = if is_origin_exempt(world, origin_camera) {
            [0.0; 3]
        } else {
            cache.origin_offset
        };
        let world_pos = [
            f64::from(eye.x) + cam_offset[0],
            f64::from(eye.y) + cam_offset[1],
            f64::from(eye.z) + cam_offset[2],
        ];
        // P1-10: Use ViewVisibility::capture so Camera.render_layers, FrozenVisibility, and
        // CameraEntityExclusions3d match WaterFeature3d & VolumetricFogFeature3d identically.
        let visibility = nara_render_3d::ViewVisibility::capture(world, view);
        let Some(probe) = WaterlineProbeView::from_mapping(
            view.camera_entity,
            mapping,
            eye,
            forward,
            visibility.layers(),
        ) else {
            cache.probes.insert(key, None);
            return None;
        };
        let profile = cache
            .evaluator
            .probe_near_plane(world, probe, |entity, layers| {
                visibility.sees(entity, layers)
            });
        #[cfg(test)]
        {
            cache.probe_count += 1;
        }
        let result = Some((profile, world_pos, elapsed));
        cache.probes.insert(key, result);
        result
    }
}

impl PostProcessPass for WaterLensPass3d {
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(
        &self,
    ) -> Option<nara_render_core::gpu::post_process::PostProcessPassTransfer> {
        Some(nara_render_core::gpu::post_process::transfer_post_process::<Self>)
    }

    fn render_domain(&self) -> Option<RenderDomain> {
        Some(RenderDomain::Display)
    }

    fn overwrites_viewport(&self) -> bool {
        true
    }

    fn required_view_transients(&self) -> &[&'static str] {
        &[]
    }

    fn view_scope(&self, world: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
        let compact_budget =
            ResolvedRenderConfig::for_world(world).memory.preset == RenderBudgetPreset::CompactTbdr;
        let target = frame.temporal_target();
        let stamp = frame.presentation_stamp();
        let stage_updates = stamp.submission_id.is_some();
        let mut active_views = Vec::new();
        for view in frame.views() {
            // Only HDR cameras run WaterLensPass3d; SDR cameras must neither run nor pollute
            // wet-lens history.
            if world.get::<HdrSettings>(view.camera_entity).is_none() {
                continue;
            }
            let Some((profile, world_pos, elapsed)) = self.probe_view(world, frame, view) else {
                continue;
            };
            let (raw_settings, explicit_settings) =
                Self::resolve_settings(world, view.camera_entity);
            let disabled_or_invalid = !raw_settings.enabled || raw_settings.validate().is_err();
            let mut settings = raw_settings.sanitized();
            if disabled_or_invalid {
                settings.enabled = false;
            }
            let cut_rev = world
                .get::<CameraCut3d>(view.camera_entity)
                .map(|c| c.revision());
            let lighting_cut_rev = world
                .get::<CameraLightingCut3d>(view.camera_entity)
                .map(|c| c.revision());
            let step = WetLensStepInput {
                world_id: world.id(),
                camera: view.camera_entity,
                submersion: profile.state,
                world_pos,
                elapsed,
                cut_rev,
                lighting_cut_rev,
                reset_geometry: false,
                reset_lighting: false,
                settings,
                compact_budget,
                explicit_settings,
            };
            let next = lock(&self.commits.tracker).evaluate(target, view.id, step);
            // Stage updates only when `submission_id` is assigned so `plan_submission`'s initial
            // unstamped `view_scope` call never leaves orphaned `submission_id: None` entries.
            if stage_updates {
                lock(&self.commits.tracker).stage(target, stamp, view.id, next);
            }
            if disabled_or_invalid {
                continue;
            }

            let meniscus_on = profile.state == SubmersionState3d::Straddling
                && settings.meniscus_enabled
                && settings.meniscus_thickness_px > 0.0;
            let wet_on = profile.state != SubmersionState3d::FullySubmerged
                && next.wetness > WETNESS_EPSILON
                && settings.wet_lens_enabled
                && (!compact_budget || explicit_settings);
            if meniscus_on || wet_on {
                active_views.push(view.id);
            }
        }
        PostProcessViewScope::Views(active_views)
    }

    fn plan_view_with_gpu(
        &self,
        _: &World,
        _: &RenderFramePacket,
        output: PooledTextureDescriptor,
        _: &GpuContext,
        invocation: PostProcessInvocation<'_>,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        let ok = output.sample_count == 1
            && output.format == HDR_SCENE_FORMAT
            && output
                .usage
                .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
            && invocation.view.is_some_and(|v| {
                v.dimension() == ViewDimension::ThreeD && v.mapping_3d().is_some()
            });
        Ok(ok.then(Vec::new))
    }

    fn begin_planning(&mut self) {
        self.prepared.clear();
        lock(&self.probe_cache).clear_planning();
    }

    fn begin_frame(&mut self) {
        self.prepared.clear();
        if let Some(gpu) = &mut self.gpu {
            gpu.groups.begin_frame();
        }
    }

    fn prepare_view(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        invocation: PostProcessInvocation<'_>,
    ) {
        let Some(view) = invocation.view else {
            return;
        };
        if world.get::<HdrSettings>(view.camera_entity).is_none() {
            return;
        }
        let Some((profile, world_pos, elapsed)) = self.probe_view(world, frame, view) else {
            return;
        };
        let (raw_settings, explicit_settings) = Self::resolve_settings(world, view.camera_entity);
        let compact_budget =
            ResolvedRenderConfig::for_world(world).memory.preset == RenderBudgetPreset::CompactTbdr;
        let cut_rev = world
            .get::<CameraCut3d>(view.camera_entity)
            .map(|c| c.revision());
        let lighting_cut_rev = world
            .get::<CameraLightingCut3d>(view.camera_entity)
            .map(|c| c.revision());
        let pre_exposure =
            Self::scene_pre_exposure(world, view.camera_entity, frame.post_process_mode());
        self.prepared.push(
            frame,
            invocation,
            PreparedWaterLens {
                profile,
                settings: raw_settings.sanitized(),
                compact_budget,
                explicit_settings,
                target: frame.temporal_target(),
                stamp: frame.presentation_stamp(),
                world_id: world.id(),
                camera: view.camera_entity,
                world_pos,
                elapsed,
                cut_rev,
                lighting_cut_rev,
                pre_exposure,
                stats: world.get_resource::<WaterLensBindingStats>().cloned(),
            },
        );
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (view_id, view) = crate::camera_view(context, graph, false, false)?;
        let prepared = self.prepared.take(context)?;
        let color_read = graph.read(0)?;
        let color_write = graph.write(0)?;
        let display_region: nara_render_core::gpu::RegionUniform = nara_render_core::ImageRegion {
            active: view.viewport,
            allocation: view.attachment_extent,
        }
        .try_into()
        .map_err(|_| WgpuRenderError::InvalidTarget("invalid display region"))?;

        // Re-evaluate with exact per-frame temporal reset flags (reset_geometry / reset_lighting).
        let step = WetLensStepInput {
            world_id: prepared.world_id,
            camera: prepared.camera,
            submersion: prepared.profile.state,
            world_pos: prepared.world_pos,
            elapsed: prepared.elapsed,
            cut_rev: prepared.cut_rev,
            lighting_cut_rev: prepared.lighting_cut_rev,
            reset_geometry: view.temporal.reset_geometry,
            reset_lighting: view.temporal.reset_lighting,
            settings: prepared.settings,
            compact_budget: prepared.compact_budget,
            explicit_settings: prepared.explicit_settings,
        };
        let next_state = {
            let mut tracker = lock(&self.commits.tracker);
            let next = tracker.evaluate(prepared.target, view_id, step);
            if prepared.stamp.submission_id.is_some() {
                tracker.stage(prepared.target, prepared.stamp, view_id, next);
            }
            next
        };

        let is_straddling = prepared.profile.state == SubmersionState3d::Straddling;
        let meniscus_active = is_straddling
            && prepared.settings.meniscus_enabled
            && prepared.settings.meniscus_thickness_px > 0.0;
        let straddle_mode = if meniscus_active {
            2.0
        } else if is_straddling {
            1.0
        } else {
            0.0
        };
        let wet_active = prepared.profile.state != SubmersionState3d::FullySubmerged
            && next_state.wetness > WETNESS_EPSILON
            && prepared.settings.wet_lens_enabled
            && (!prepared.compact_budget || prepared.explicit_settings);

        // P2-11: Use per-view extracted dominant directional light and camera pre-exposure so
        // highlights respect camera render layers, light visibility, and HDR exposure stops.
        let sun_radiance = view.sun_radiance.to_vec3();
        let (sun_color, sun_elevation) = if sun_radiance.max_element() > 1e-5 {
            let clamped = Vec3::new(
                sun_radiance.x.min(6.0),
                sun_radiance.y.min(6.0),
                sun_radiance.z.min(6.0),
            );
            let elev = (-view.sun_direction.normalize_or(Vec3::NEG_Y).y).clamp(0.0, 1.0);
            (clamped, elev)
        } else {
            (Vec3::new(0.6, 0.72, 0.85), 0.25)
        };
        let exposure = context
            .view_pre_exposure(view_id)
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(prepared.pre_exposure);

        let uniform_data = WaterLensUniform {
            display_region,
            meniscus: [
                prepared.settings.meniscus_thickness_px,
                prepared.settings.meniscus_refraction,
                prepared.settings.meniscus_chromatic_aberration,
                prepared.settings.meniscus_lip_highlight,
            ],
            wet_lens: [
                if wet_active { next_state.wetness } else { 0.0 },
                next_state.emerge_time,
                prepared.settings.wet_lens_refraction,
                prepared.settings.wet_lens_rivulet_speed,
            ],
            camera_axes: [
                prepared.profile.screen_up_dir.x,
                prepared.profile.screen_up_dir.y,
                prepared.profile.camera_pitch_factor,
                prepared.settings.center_clear_radius,
            ],
            flags: [
                straddle_mode,
                f32::from(wet_active),
                f32::from(prepared.compact_budget),
                prepared.settings.wet_lens_intensity,
            ],
            optics: [
                prepared.profile.optics.shallow_color.x,
                prepared.profile.optics.shallow_color.y,
                prepared.profile.optics.shallow_color.z,
                exposure,
            ],
            sun_glint: [sun_color.x, sun_color.y, sun_color.z, sun_elevation],
            waterline_phi: prepared.profile.phi_grid,
        };

        if self
            .gpu
            .as_ref()
            .is_some_and(|gpu| gpu.device != *context.device)
        {
            self.gpu = None;
        }
        let gpu = self
            .gpu
            .get_or_insert_with(|| WaterLensGpu::new(context.device));
        let upload = context.upload_buffer(
            "nara_water_lens_upload",
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::bytes_of(&uniform_data),
        )?;
        context.encoder.copy_buffer_to_buffer(
            &upload,
            0,
            &gpu.uniform,
            0,
            size_of::<WaterLensUniform>() as u64,
        );

        let src_view = color_read.target.view.clone();
        let stats = prepared.stats.as_ref();
        let device = context.device;
        let group = gpu
            .groups
            .optional([src_view.clone()], [color_read.allocation_id], || {
                if let Some(s) = stats {
                    s.0.fetch_add(1, Ordering::Relaxed);
                }
                nara_render_core::gpu::GpuContext::create_bind_group(
                    device,
                    &wgpu::BindGroupDescriptor {
                        label: Some("nara_water_lens_bg"),
                        layout: &gpu.layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: gpu.uniform.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::TextureView(&src_view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::Sampler(&gpu.sampler),
                            },
                        ],
                    },
                )
            });

        let load = crate::Coverage::for_target(view.viewport, color_write.target.extent).load();
        let mut pass = nara_render_core::gpu::begin_raster_pass(
            context,
            "nara_water_lens",
            &[nara_render_core::gpu::color_attachment(
                color_write.target.view,
                load,
                None,
            )],
            None,
        );
        pass.set_viewport(
            view.viewport.physical_x as f32,
            view.viewport.physical_y as f32,
            view.viewport.physical_width as f32,
            view.viewport.physical_height as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(
            view.viewport.physical_x,
            view.viewport.physical_y,
            view.viewport.physical_width,
            view.viewport.physical_height,
        );
        pass.set_pipeline(&gpu.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }

    fn abort_frame(&mut self) {
        self.prepared.clear();
        lock(&self.probe_cache).clear_planning();
        lock(&self.commits.tracker).discard_unsubmitted();
    }

    fn clear_caches(&mut self) {
        self.prepared.clear();
        lock(&self.probe_cache).clear_planning();
        self.gpu = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn water_lens_shader_and_layout_match_webgpu_core() {
        use nara_pbr_shader::binding_budget::assert_webgpu_core;
        use nara_render_core::gpu::{PipelineTarget, adapter_matrix::check as matrix};

        let entries = water_lens_layout_entries();
        matrix(
            PipelineTarget::Raster {
                colors: &[HDR_SCENE_FORMAT],
                depth: None,
                samples: 1,
                vertex_buffers: 0,
            },
            &[&entries],
            (0, 0),
            "Restricted-1",
        );
        nara_render_3d::assert_webgpu_core_layout("water_lens", &[&entries]);
        let counts = assert_webgpu_core("water_lens", crate::builtin::WATER_LENS(), false);
        assert!(
            counts
                .iter()
                .any(|(name, c)| name == "water_lens/fs_main" && c[0] == 1)
        );
    }

    #[test]
    fn wet_lens_tracker_transactional_commit_decay_and_hard_resets() {
        let mut world = World::new();
        let cam_a = world.spawn_empty().id();
        let cam_b = world.spawn_empty().id();
        let target =
            RenderTarget::Image(nara_render_core::RenderImage2d::allocate_handle().unwrap());
        let view_id = RenderViewId::try_acquire().unwrap();
        let mut tracker = WetLensTracker::default();
        let source_gen = nara_render_core::RenderFrameSourceGeneration::try_acquire().unwrap();
        let stamp = |frame_index| RenderPresentationStamp {
            source_generation: source_gen,
            frame_index,
            submission_id: None,
        };

        let make_input = |sub: SubmersionState3d, elapsed: f64| WetLensStepInput {
            world_id: world.id(),
            camera: cam_a,
            submersion: sub,
            world_pos: [0.0, 0.0, 0.0],
            elapsed,
            cut_rev: None,
            lighting_cut_rev: None,
            reset_geometry: false,
            reset_lighting: false,
            settings: WaterLensSettings3d::default(),
            compact_budget: false,
            explicit_settings: false,
        };

        // 1. Submerge and stage, then abort (submitted = false): must NOT commit!
        let s0 = stamp(1);
        let st_sub = tracker.evaluate(
            target,
            view_id,
            make_input(SubmersionState3d::FullySubmerged, 1.0),
        );
        assert_eq!(st_sub.wetness, 1.0);
        tracker.stage(target, s0, view_id, st_sub);
        tracker.finish_target(target, s0, false);
        tracker.finish_target_publication(target, s0, false);
        assert!(tracker.current(target, view_id).is_none());

        // 1b. P1-11: Submitted = true, published = false (unpresented target / cancelled
        // publication): MUST NOT promote staged wet-lens history into committed!
        tracker.stage(target, s0, view_id, st_sub);
        tracker.finish_target(target, s0, true);
        assert!(
            tracker.current(target, view_id).is_none(),
            "finish_target(true) alone must hold staged state until publication confirms"
        );
        tracker.finish_target_publication(target, s0, false);
        assert!(
            tracker.current(target, view_id).is_none(),
            "finish_target_publication(false) must discard unpresented staged state"
        );

        // 2. Submerge, submit, AND publish (submitted = true, published = true).
        tracker.stage(target, s0, view_id, st_sub);
        tracker.finish_target(target, s0, true);
        tracker.finish_target_publication(target, s0, true);
        assert!(tracker.current(target, view_id).unwrap().was_submerged);

        // 3. Emerge to Dry -> wetness decays smoothly over duration_s = 4.5s.
        let s1 = stamp(2);
        let st_emerge_1 =
            tracker.evaluate(target, view_id, make_input(SubmersionState3d::Dry, 1.5));
        assert!(st_emerge_1.wetness > 0.3 && st_emerge_1.wetness < 1.0);
        tracker.stage(target, s1, view_id, st_emerge_1);
        tracker.finish_target(target, s1, true);
        tracker.finish_target_publication(target, s1, true);

        let st_emerge_2 =
            tracker.evaluate(target, view_id, make_input(SubmersionState3d::Dry, 2.5));
        assert!(st_emerge_2.wetness < st_emerge_1.wetness && st_emerge_2.wetness > 0.0);

        // Past duration_s -> snaps cleanly to 0.0 and removes entry from committed map (P2-10).
        let s_dry = stamp(3);
        let st_dry = tracker.evaluate(target, view_id, make_input(SubmersionState3d::Dry, 7.0));
        assert_eq!(st_dry.wetness, 0.0);
        tracker.stage(target, s_dry, view_id, st_dry);
        tracker.finish_target(target, s_dry, true);
        tracker.finish_target_publication(target, s_dry, true);
        assert!(
            tracker.current(target, view_id).is_none(),
            "fully evaporated dry view must be pruned from committed map"
        );

        // Restore active wet state for hard-reset tests.
        let s_wet = stamp(4);
        tracker.stage(target, s_wet, view_id, st_emerge_1);
        tracker.finish_target(target, s_wet, true);
        tracker.finish_target_publication(target, s_wet, true);

        // 4. Hard resets from active wet state:
        // (a) CameraCut3d revision change
        let mut cut = make_input(SubmersionState3d::Dry, 1.7);
        cut.cut_rev = Some(1);
        assert_eq!(tracker.evaluate(target, view_id, cut).wetness, 0.0);

        // (b) CameraLightingCut3d revision change
        let mut lcut = make_input(SubmersionState3d::Dry, 1.7);
        lcut.lighting_cut_rev = Some(2);
        assert_eq!(tracker.evaluate(target, view_id, lcut).wetness, 0.0);

        // (c) reset_geometry / reset_lighting
        let mut rg = make_input(SubmersionState3d::Dry, 1.7);
        rg.reset_geometry = true;
        assert_eq!(tracker.evaluate(target, view_id, rg).wetness, 0.0);
        let mut rl = make_input(SubmersionState3d::Dry, 1.7);
        rl.reset_lighting = true;
        assert_eq!(tracker.evaluate(target, view_id, rl).wetness, 0.0);

        // (d) Teleport > 25 m
        let mut tp = make_input(SubmersionState3d::Dry, 1.7);
        tp.world_pos = [30.0, 0.0, 0.0];
        assert_eq!(tracker.evaluate(target, view_id, tp).wetness, 0.0);

        // (e) Camera entity change
        let mut cam_change = make_input(SubmersionState3d::Dry, 1.7);
        cam_change.camera = cam_b;
        assert_eq!(tracker.evaluate(target, view_id, cam_change).wetness, 0.0);

        // (f) CompactTbdr auto-off without explicit settings, enabled with explicit settings!
        let mut compact_auto = make_input(SubmersionState3d::Dry, 1.7);
        compact_auto.compact_budget = true;
        compact_auto.explicit_settings = false;
        assert_eq!(tracker.evaluate(target, view_id, compact_auto).wetness, 0.0);

        let mut compact_explicit = compact_auto;
        compact_explicit.explicit_settings = true;
        assert!(tracker.evaluate(target, view_id, compact_explicit).wetness > 0.0);
    }

    #[test]
    fn discard_presentation_rolls_back_published_wetness_without_leaking_to_next_dry_frame() {
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        let window_id = nara_core::WindowId::PRIMARY;
        let target = RenderTarget::Window(window_id);
        let view_id = RenderViewId::try_acquire().unwrap();
        let source_gen = nara_render_core::RenderFrameSourceGeneration::try_acquire().unwrap();
        let stamp = |frame_index, sub: u64| RenderPresentationStamp {
            source_generation: source_gen,
            frame_index,
            submission_id: std::num::NonZeroU64::new(sub),
        };
        let make_input = |sub: SubmersionState3d, elapsed: f64| WetLensStepInput {
            world_id: world.id(),
            camera: cam,
            submersion: sub,
            world_pos: [0.0, 0.0, 0.0],
            elapsed,
            cut_rev: None,
            lighting_cut_rev: None,
            reset_geometry: false,
            reset_lighting: false,
            settings: WaterLensSettings3d::default(),
            compact_budget: false,
            explicit_settings: false,
        };

        let commits = WaterLensCommits::default();
        let mut feature = commits.clone();

        // 1. Frame 1 (submerged) submitted & published, then swapchain presentation discarded!
        let s1 = stamp(1, 1);
        let wet_state = lock(&commits.tracker).evaluate(
            target,
            view_id,
            make_input(SubmersionState3d::FullySubmerged, 1.0),
        );
        lock(&commits.tracker).stage(target, s1, view_id, wet_state);
        lock(&commits.tracker).finish_target(target, s1, true);
        lock(&commits.tracker).finish_target_publication(target, s1, true);
        assert!(lock(&commits.tracker).current(target, view_id).is_some());

        feature.discard_presentation(target, s1);
        assert!(
            lock(&commits.tracker).current(target, view_id).is_none(),
            "discard_presentation must roll back previously published wetness"
        );
        let next_dry = lock(&commits.tracker).evaluate(
            target,
            view_id,
            make_input(SubmersionState3d::Dry, 1.2),
        );
        assert_eq!(
            next_dry.wetness, 0.0,
            "discarded submerged frame must never leak wetness onto next dry frame"
        );

        // 2. Publish s2 (submerged), then s3 (evaporating dry), then discard s3 -> restores s2!
        let s2 = stamp(2, 2);
        let s2_state = lock(&commits.tracker).evaluate(
            target,
            view_id,
            make_input(SubmersionState3d::FullySubmerged, 2.0),
        );
        lock(&commits.tracker).stage(target, s2, view_id, s2_state);
        lock(&commits.tracker).finish_target(target, s2, true);
        lock(&commits.tracker).finish_target_publication(target, s2, true);

        let s3 = stamp(3, 3);
        let s3_state = lock(&commits.tracker).evaluate(
            target,
            view_id,
            make_input(SubmersionState3d::Dry, 8.0), // fully evaporated -> removed from committed
        );
        assert_eq!(s3_state.wetness, 0.0);
        lock(&commits.tracker).stage(target, s3, view_id, s3_state);
        lock(&commits.tracker).finish_target(target, s3, true);
        lock(&commits.tracker).finish_target_publication(target, s3, true);
        assert!(lock(&commits.tracker).current(target, view_id).is_none());

        feature.discard_presentation(target, s3);
        let restored = lock(&commits.tracker)
            .current(target, view_id)
            .expect("discarding evaporated frame restores prior wet baseline");
        assert!(restored.was_submerged);
        assert_eq!(restored.last_stamp, Some(s2));
    }

    #[test]
    fn water_lens_pass_gates_staging_sdr_exposure_and_caches_probes() {
        use nara_core::{Color, Mat4};
        use nara_render_core::{
            Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
            RenderImagePacket, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
            frame::PresentationEpoch,
        };
        use nara_render_data::{Camera, CameraProjection, RenderLayers};
        use nara_render_data_3d::Water3d;
        use nara_scene::spatial::{GlobalTransform, InheritedVisibility};
        use std::num::NonZeroU64;

        let mut world = World::new();
        world.spawn((
            Water3d {
                infinite_ocean: true,
                wave_amplitude: 0.0,
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let mut pbr_cam = Camera::pbr_3d();
        pbr_cam.pbr_mut().unwrap().exposure = 2.0;

        // HDR camera with AutoExposure3d { enabled: false } -> must use camera exposure (2^2 = 4.0)!
        let hdr_cam = world
            .spawn((
                pbr_cam,
                HdrSettings::default(),
                nara_render_3d::AutoExposure3d {
                    enabled: false,
                    ..Default::default()
                },
            ))
            .id();
        // Second HDR camera (with AutoExposure3d { enabled: true } -> pre_exposure = 1.0).
        let hdr_auto_cam = world
            .spawn((
                pbr_cam,
                HdrSettings::default(),
                nara_render_3d::AutoExposure3d {
                    enabled: true,
                    ..Default::default()
                },
            ))
            .id();
        // SDR camera (no HdrSettings) -> must be excluded from view_scope & staging!
        let sdr_cam = world.spawn(pbr_cam).id();

        assert_eq!(
            WaterLensPass3d::scene_pre_exposure(&world, hdr_cam, PostProcessMode::Inherit),
            4.0,
            "AutoExposure3d {{ enabled: false }} must match Gpu3dPass camera exposure parity"
        );
        assert_eq!(
            WaterLensPass3d::scene_pre_exposure(&world, hdr_auto_cam, PostProcessMode::Inherit),
            1.0,
            "AutoExposure3d {{ enabled: true }} must yield pre_exposure == 1.0"
        );

        let extent = Extent2d::new(128, 72).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let image_handle = RenderImage2d::allocate_handle().unwrap();
        let image_pkt = RenderImagePacket::new(image_handle, extent).unwrap();
        let target = RenderTarget::Image(image_handle);
        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.15,
            far: Some(100.0),
        };
        let make_view = |cam: Entity, id: RenderViewId, pos: Vec3, order: i32| ExtractedView {
            id,
            camera_entity: cam,
            order,
            viewport,
            mapping: proj
                .view_mapping(Mat4::from_translation(pos), viewport)
                .unwrap()
                .into(),
            target,
            load: ViewLoadOp::Clear(Color::BLACK),
            view_layers: RenderLayers::DEFAULT.mask(),
        };

        let v_hdr_a = RenderViewId::try_acquire().unwrap();
        let v_hdr_b = RenderViewId::try_acquire().unwrap();
        let v_sdr = RenderViewId::try_acquire().unwrap();
        let source_gen = RenderFrameSourceGeneration::try_acquire().unwrap();
        let make_packet = |pos_a: Vec3, pos_b: Vec3, pos_sdr: Vec3, frame_index: u64| {
            let mut views = ExtractedViews::default();
            views.push(make_view(hdr_cam, v_hdr_a, pos_a, 0));
            views.push(make_view(hdr_auto_cam, v_hdr_b, pos_b, 1));
            views.push(make_view(sdr_cam, v_sdr, pos_sdr, 2));
            build_image_render_frame_packet(source_gen, frame_index, &views, image_pkt)
                .unwrap()
                .unwrap()
        };

        let commits = WaterLensCommits::default();
        let mut feature = commits.clone();
        let mut pass = WaterLensPass3d::new(commits.clone());

        // 1. Double view_scope (submission_id: None then Some(1)) + prepare_view:
        //    - hdr_a straddling (y=0), hdr_b submerged (y=-2), sdr straddling (y=0)
        //    - SDR excluded from view_scope and staged
        //    - Unstamped call stages 0 entries; stamped call stages only HDR views
        //    - Single ECS capture + single probe per HDR view across view_scope x2 + prepare_view!
        pass.begin_planning();
        let unstamped = make_packet(Vec3::ZERO, Vec3::Y * -2.0, Vec3::ZERO, 1);
        let scope1 = pass.view_scope(&world, &unstamped);
        assert_eq!(scope1, PostProcessViewScope::Views(vec![v_hdr_a]));
        assert_eq!(
            lock(&commits.tracker).staged_len(),
            0,
            "unstamped view_scope (submission_id: None) must never stage tracker entries"
        );

        let mut stamped = unstamped.clone();
        stamped.set_submission(
            NonZeroU64::new(1).unwrap(),
            PresentationEpoch::new(std::sync::Weak::new()),
        );
        let scope2 = pass.view_scope(&world, &stamped);
        assert_eq!(scope2, PostProcessViewScope::Views(vec![v_hdr_a]));
        assert_eq!(
            lock(&commits.tracker).staged_len(),
            2,
            "only the 2 HDR views (not SDR) should be staged"
        );

        // Simulate begin_frame -> prepare_view for active view (must hit probe cache!).
        pass.begin_frame();
        pass.prepare_view(
            &world,
            &stamped,
            PostProcessInvocation {
                view: Some(&stamped.views()[0]),
                index: 0,
            },
        );
        {
            let cache = lock(&pass.probe_cache);
            assert_eq!(
                cache.capture_count, 1,
                "ECS water/exclusion capture must execute once per submission"
            );
            assert_eq!(
                cache.probe_count, 2,
                "each HDR view must be probed exactly once across double view_scope + prepare_view"
            );
        }

        // Publish submission 1 -> staged drains to 0, hdr_b committed under temporal_target!
        feature.finish_target(&stamped, true);
        feature.finish_target_publication(&stamped, true);
        assert_eq!(
            lock(&commits.tracker).staged_len(),
            0,
            "staged queue must be completely empty after publication (zero orphaned None entries)"
        );
        assert!(
            lock(&commits.tracker)
                .current(stamped.temporal_target(), v_hdr_b)
                .is_some_and(|s| s.was_submerged),
            "tracker must commit submerged HDR view"
        );
        assert!(
            lock(&commits.tracker)
                .current(stamped.temporal_target(), v_sdr)
                .is_none(),
            "SDR camera must never pollute tracker state"
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn noop_pipeline_preserves_wet_lens_decay_via_temporal_target_and_drains_staged() {
        use nara_app::App;
        use nara_asset::AssetPlugin;
        use nara_render_3d::Render3dCorePlugin;
        use nara_render_core::{
            Extent2d, RenderFrameTarget, RenderPlugin, RenderTarget, gpu::GpuContext,
        };
        use nara_render_data::{Camera, CameraProjection};
        use nara_render_data_3d::Water3d;
        use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};
        use nara_scene::spatial::{SpatialPlugin, Transform};
        use std::time::Duration;

        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::NOOP;
        desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();

        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpatialPlugin,
            RenderPlugin::default(),
            nara_post_process::PostProcessPlugin,
            Render3dCorePlugin,
            crate::PostProcess3dPlugin,
        ))
        .unwrap();
        let extent = Extent2d::new(128, 72).unwrap();
        let mut builder =
            OffscreenRunner::builder(gpu, app, extent, OffscreenRunnerConfig::default()).unwrap();
        let primary = builder.primary_image();
        let stats = WaterLensBindingStats::default();
        let cam_id;
        {
            let world = builder.app_mut().world_mut().unwrap();
            world.insert_resource(stats.clone());
            world.spawn((
                Water3d {
                    infinite_ocean: true,
                    wave_amplitude: 0.0,
                    ..Default::default()
                },
                Transform::IDENTITY,
            ));
            cam_id = world
                .spawn((
                    Camera {
                        target: RenderTarget::Image(primary.image()),
                        projection: CameraProjection::Perspective {
                            fov_y: 1.0,
                            near: 0.15,
                            far: Some(100.0),
                        },
                        ..Camera::pbr_3d()
                    },
                    HdrSettings::default(),
                    WaterLensSettings3d::default(),
                    Transform::from_translation(Vec3::Y * 3.0),
                ))
                .id();
        }
        let mut runner = builder.start().unwrap();

        // 1. Clean dry frame runs real plan_submission (double view_scope) and skips WaterLensPass3d.
        let _ = runner.step(Duration::from_secs_f64(0.1)).unwrap();
        assert_eq!(stats.created(), 0, "dry frame must skip WaterLensPass3d");

        // 2. Submerge camera at y = -2.0 -> commits wet state via WaterLensCommits.
        runner
            .runtime_mut()
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    *world.get_mut::<Transform>(cam_id).unwrap() =
                        Transform::from_translation(Vec3::Y * -2.0);
                });
            })
            .unwrap();
        let sub_out = runner.step(Duration::from_secs_f64(0.5)).unwrap();
        let sub_pkt = sub_out
            .report
            .presented_packet(RenderFrameTarget::Image(primary))
            .unwrap()
            .clone();
        let view_id = sub_pkt.views()[0].id;
        assert!(sub_pkt.presentation_stamp().submission_id.is_some());

        // 3. Emerge to y = +2.0 -> WaterLensPass3d runs wet-lens emergence via temporal_target()!
        runner
            .runtime_mut()
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    *world.get_mut::<Transform>(cam_id).unwrap() =
                        Transform::from_translation(Vec3::Y * 2.0);
                });
            })
            .unwrap();
        let emerge_out = runner.step(Duration::from_secs_f64(0.25)).unwrap();
        let emerge_pkt = emerge_out
            .report
            .presented_packet(RenderFrameTarget::Image(primary))
            .unwrap()
            .clone();
        assert!(
            stats.created() >= 1,
            "emerging from water must execute WaterLensPass3d"
        );
        assert_eq!(emerge_pkt.temporal_target(), sub_pkt.temporal_target());

        // 4. Verify standalone WaterLensPass3d + WaterLensCommits keys by temporal_target()
        //    and leaves staged empty across double view_scope + publication.
        let commits = WaterLensCommits::default();
        let mut feature = commits.clone();
        let mut pass = WaterLensPass3d::new(commits.clone());
        let world = runner.runtime().world();
        pass.begin_planning();
        let _ = pass.view_scope(world, &sub_pkt);
        feature.finish_target(&sub_pkt, true);
        feature.finish_target_publication(&sub_pkt, true);
        assert_eq!(lock(&commits.tracker).staged_len(), 0);
        assert!(
            lock(&commits.tracker)
                .current(sub_pkt.temporal_target(), view_id)
                .is_some_and(|s| s.was_submerged)
        );

        pass.begin_planning();
        let scope = pass.view_scope(world, &emerge_pkt);
        assert_eq!(
            scope,
            PostProcessViewScope::Views(vec![view_id]),
            "emergence frame must preserve wet-lens decay via temporal_target()"
        );
    }

    #[test]
    fn discard_presentation_prevents_stale_wetness_resurrection_and_chain_patches_across_dry_frame()
    {
        let mut world = World::new();
        let cam = world.spawn_empty().id();
        let target = RenderTarget::Window(nara_core::WindowId::PRIMARY);
        let view_id = RenderViewId::try_acquire().unwrap();
        let source_gen = RenderFrameSourceGeneration::try_acquire().unwrap();
        let stamp = |frame_index, sub: u64| RenderPresentationStamp {
            source_generation: source_gen,
            frame_index,
            submission_id: std::num::NonZeroU64::new(sub),
        };
        let make_input = |sub: SubmersionState3d, elapsed: f64| WetLensStepInput {
            world_id: world.id(),
            camera: cam,
            submersion: sub,
            world_pos: [0.0, 0.0, 0.0],
            elapsed,
            cut_rev: None,
            lighting_cut_rev: None,
            reset_geometry: false,
            reset_lighting: false,
            settings: WaterLensSettings3d::default(),
            compact_budget: false,
            explicit_settings: false,
        };
        let publish = |tracker: &mut WetLensTracker,
                       s: RenderPresentationStamp,
                       sub: SubmersionState3d,
                       elapsed: f64| {
            let next = tracker.evaluate(target, view_id, make_input(sub, elapsed));
            tracker.stage(target, s, view_id, next);
            tracker.finish_target(target, s, true);
            tracker.finish_target_publication(target, s, true);
            next
        };

        // Case 1: Stale wetness resurrection (s1=Wet, s2=Dry, s3=Dry; discard s2 -> must stay Dry!).
        let mut tracker = WetLensTracker::default();
        let s1 = stamp(1, 1);
        let s2 = stamp(2, 2);
        let s3 = stamp(3, 3);
        publish(&mut tracker, s1, SubmersionState3d::FullySubmerged, 1.0);
        assert!(tracker.current(target, view_id).is_some());
        publish(&mut tracker, s2, SubmersionState3d::Dry, 10.0);
        assert!(tracker.current(target, view_id).is_none());
        publish(&mut tracker, s3, SubmersionState3d::Dry, 11.0);
        assert!(tracker.current(target, view_id).is_none());

        tracker.discard_presentation(target, s2);
        assert!(
            tracker.current(target, view_id).is_none(),
            "discarding middle dry s2 must not resurrect stale s1 wetness while newer dry s3 stands"
        );
        // Now discarding s3 as well restores s1 via the patched backup chain.
        tracker.discard_presentation(target, s3);
        let restored = tracker
            .current(target, view_id)
            .expect("discarding both s2 and s3 must restore s1 wet baseline");
        assert_eq!(restored.last_stamp, Some(s1));

        // Case 2: Chain-patch across dry frame (s1=Wet, s2=Dry, s3=Wet; discard s2 then s3 -> restores Wet(s1)!).
        let mut tracker2 = WetLensTracker::default();
        let a1 = stamp(10, 10);
        let a2 = stamp(11, 11);
        let a3 = stamp(12, 12);
        publish(&mut tracker2, a1, SubmersionState3d::FullySubmerged, 1.0);
        publish(&mut tracker2, a2, SubmersionState3d::Dry, 10.0);
        publish(&mut tracker2, a3, SubmersionState3d::FullySubmerged, 12.0);
        assert_eq!(
            tracker2.current(target, view_id).unwrap().last_stamp,
            Some(a3)
        );
        tracker2.discard_presentation(target, a2);
        assert_eq!(
            tracker2.current(target, view_id).unwrap().last_stamp,
            Some(a3),
            "discarding intermediate s2 must keep current s3 active"
        );
        tracker2.discard_presentation(target, a3);
        let restored2 = tracker2
            .current(target, view_id)
            .expect("discarding s2 then s3 across dry frame must restore Wet(s1)");
        assert!(restored2.was_submerged);
        assert_eq!(restored2.last_stamp, Some(a1));

        // Case 3: retire_targets must prune staged entries for retired targets/stamps.
        let s_staged = stamp(20, 20);
        let next = tracker2.evaluate(
            target,
            view_id,
            make_input(SubmersionState3d::FullySubmerged, 20.0),
        );
        tracker2.stage(target, s_staged, view_id, next);
        assert_eq!(tracker2.staged_len(), 1);
        tracker2.retire_targets(&|t, st| t == target && st == s_staged);
        assert_eq!(
            tracker2.staged_len(),
            0,
            "retire_targets must prune staged entries belonging to retired stamps"
        );
    }

    #[test]
    fn probe_cache_invalidates_on_world_tick_and_inherits_origin_exemption() {
        use nara_core::{Color, Mat4};
        use nara_render_core::{
            Extent2d, ExtractedView, ExtractedViews, RenderImage2d, RenderImagePacket, ViewLoadOp,
            ViewportRect, build_image_render_frame_packet,
        };
        use nara_render_data::{Camera, CameraProjection, RenderLayers};
        use nara_render_data_3d::Water3d;
        use nara_scene::spatial::{GlobalTransform, InheritedVisibility, OriginExempt};

        let mut world = World::new();
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: [500.0, 0.0, -300.0],
            generation: 1,
            ..Default::default()
        });
        let water = world
            .spawn((
                Water3d {
                    infinite_ocean: true,
                    wave_amplitude: 0.0,
                    ..Default::default()
                },
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let view_id = RenderViewId::try_acquire().unwrap();
        let parent_cam = world.spawn((Camera::pbr_3d(), OriginExempt)).id();
        let child_cam = world
            .spawn((
                Camera::pbr_3d(),
                HdrSettings::default(),
                nara_render_3d::PbrViewInheritance {
                    consumer: view_id,
                    camera: parent_cam,
                    override_fog: false,
                },
            ))
            .id();

        let extent = Extent2d::new(64, 64).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let image_handle = RenderImage2d::allocate_handle().unwrap();
        let image_pkt = RenderImagePacket::new(image_handle, extent).unwrap();
        let target = RenderTarget::Image(image_handle);
        let proj = CameraProjection::Perspective {
            fov_y: 1.0,
            near: 0.1,
            far: Some(100.0),
        };
        let source_gen = RenderFrameSourceGeneration::try_acquire().unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: view_id,
            camera_entity: child_cam,
            order: 0,
            viewport,
            mapping: proj
                .view_mapping(Mat4::from_translation(Vec3::new(1.0, 2.0, 3.0)), viewport)
                .unwrap()
                .into(),
            target,
            load: ViewLoadOp::Clear(Color::BLACK),
            view_layers: RenderLayers::DEFAULT.mask(),
        });
        let pkt = build_image_render_frame_packet(source_gen, 1, &views, image_pkt)
            .unwrap()
            .unwrap();

        let pass = WaterLensPass3d::new(WaterLensCommits::default());
        let (profile1, world_pos1, _) = pass.probe_view(&world, &pkt, &pkt.views()[0]).unwrap();
        assert_eq!(profile1.state, SubmersionState3d::Dry);
        assert_eq!(
            world_pos1,
            [1.0, 2.0, 3.0],
            "child camera with PbrViewInheritance to OriginExempt parent must not add global origin offset"
        );
        // Same world tick & frame -> hits probe cache.
        let _ = pass.probe_view(&world, &pkt, &pkt.views()[0]).unwrap();
        assert_eq!(lock(&pass.probe_cache).capture_count, 1);
        assert_eq!(lock(&pass.probe_cache).probe_count, 1);

        // Mutate water height in ECS without calling begin_planning() -> change tick invalidates cache!
        world.increment_change_tick();
        *world.get_mut::<GlobalTransform>(water).unwrap() =
            GlobalTransform::from(nara_scene::spatial::Transform::from_xyz(0.0, 5.0, 0.0));
        let (profile2, _, _) = pass.probe_view(&world, &pkt, &pkt.views()[0]).unwrap();
        assert_eq!(
            profile2.state,
            SubmersionState3d::FullySubmerged,
            "mutating world must invalidate WaterlineProbeCache even without begin_planning()"
        );
        assert_eq!(lock(&pass.probe_cache).capture_count, 2);
        assert_eq!(lock(&pass.probe_cache).probe_count, 2);
    }
}
