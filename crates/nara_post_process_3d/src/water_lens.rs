//! Display-space split-screen waterline meniscus and wet-lens emergence post-process pass.
//!
//! Runs at [`nara_render_core::gpu::PostProcessStage::AfterView`] in [`RenderDomain::Display`]
//! with zero scratch textures, zero forced depth resolves, and transactional state commits via
//! [`WaterLensCommits`]. Completely skipped (`empty view_scope`) when dry with `wetness == 0`
//! or when fully submerged.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use bytemuck::{Pod, Zeroable};
use nara_core::{Vec2, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{FeatureDescriptor, RenderFeature3d, RenderFeature3dStage};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId, ViewDimension,
    gpu::{
        GpuContext, GraphPass, PooledTextureDescriptor, RenderBudgetPreset, RenderDomain,
        RenderPassContext, ResidencyBindGroupCache, ResolvedRenderConfig, WgpuRenderError,
        post_process::{
            HDR_SCENE_FORMAT, PostProcessInvocation, PostProcessPass, PostProcessViewScope,
            PreparedViews,
        },
    },
};
use nara_render_data::CameraCut3d;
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

/// Pure transactional wet-lens tracker shared between [`WaterLensPass3d`] and [`WaterLensCommits`].
#[derive(Default)]
pub struct WetLensTracker {
    committed: HashMap<(RenderTarget, RenderViewId), WetLensViewState>,
    staged: Vec<StagedWetLens>,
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
        while i < self.staged.len() {
            if self.staged[i].target == target && self.staged[i].stamp == stamp {
                let entry = self.staged.swap_remove(i);
                if published {
                    // P2-10: Keep committed map bounded — remove dry zero-wetness views instead
                    // of accumulating every dry RenderViewId forever across camera churn.
                    if entry.next.wetness > WETNESS_EPSILON || entry.next.was_submerged {
                        self.committed
                            .insert((entry.target, entry.view_id), entry.next);
                    } else {
                        self.committed.remove(&(entry.target, entry.view_id));
                    }
                }
            } else {
                i += 1;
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
                    frame.logical_target() == target
                        && frame.views().iter().any(|v| v.id == view_id)
                })
        });
    }

    pub fn discard_unsubmitted(&mut self) {
        self.staged.clear();
    }

    pub fn retire_targets(
        &mut self,
        retired: &dyn Fn(RenderTarget, RenderPresentationStamp) -> bool,
    ) {
        self.committed.retain(|&(target, _), state| {
            state.last_stamp.is_none_or(|stamp| !retired(target, stamp))
        });
    }

    #[must_use]
    pub fn current(&self, target: RenderTarget, view_id: RenderViewId) -> Option<WetLensViewState> {
        self.committed.get(&(target, view_id)).copied()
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
            frame.logical_target(),
            frame.presentation_stamp(),
            submitted && live,
        );
    }

    fn finish_target_publication(&mut self, frame: &RenderFramePacket, published: bool) {
        let live = frame.image_registration().is_none_or(|r| r.is_live());
        lock(&self.tracker).finish_target_publication(
            frame.logical_target(),
            frame.presentation_stamp(),
            published && live,
        );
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
            groups: ResidencyBindGroupCache::new(8, 4),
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

/// Renders the curved waterline meniscus while straddling a water surface and wet-lens
/// droplets/rivulets upon emerging into air. Runs in Display space (`D`) with zero scratch
/// textures and zero forced depth resolves.
///
/// Construct via [`crate::install_post_process_3d`] so the paired transactional history committer
/// (`WaterLensCommits`) is registered on `Gpu3dPass`.
pub struct WaterLensPass3d {
    commits: WaterLensCommits,
    evaluator: Mutex<CameraWaterlineEvaluator>,
    prepared: PreparedViews<PreparedWaterLens>,
    gpu: Option<WaterLensGpu>,
}

impl WaterLensPass3d {
    pub(crate) fn new(commits: WaterLensCommits) -> Self {
        Self {
            commits,
            evaluator: Mutex::new(CameraWaterlineEvaluator::default()),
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

    fn pre_exposure_for_camera(world: &World, camera: Entity) -> f32 {
        if world
            .get::<nara_render_3d::AutoExposure3d>(camera)
            .is_some()
        {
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
        let mapping = view.mapping_3d()?;
        let eye = mapping
            .camera_world_position()
            .or_else(|| mapping.ray(Vec2::ZERO).map(|r| r.origin()))?;
        let forward = mapping
            .world_to_view_normal_matrix()
            .map(|basis| -basis.transpose().z_axis)
            .or_else(|| mapping.ray(Vec2::ZERO).map(|r| r.direction()))?
            .normalize_or(Vec3::NEG_Z);
        // P1-10: Use ViewVisibility::capture so Camera.render_layers, FrozenVisibility, and
        // CameraEntityExclusions3d match WaterFeature3d & VolumetricFogFeature3d identically.
        let visibility = nara_render_3d::ViewVisibility::capture(world, view);
        let elapsed = nara_render_core::water_elapsed_from_time(world, frame.captured_time());
        let env = EnvironmentSnapshot3d::capture(world);
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let cam_offset = if is_origin_exempt(world, view.camera_entity) {
            [0.0; 3]
        } else {
            origin.accumulated_offset
        };
        let world_pos = [
            f64::from(eye.x) + cam_offset[0],
            f64::from(eye.y) + cam_offset[1],
            f64::from(eye.z) + cam_offset[2],
        ];

        let mut eval = lock(&self.evaluator);
        eval.capture(world, env, elapsed);
        let probe = WaterlineProbeView::from_mapping(
            view.camera_entity,
            mapping,
            eye,
            forward,
            visibility.layers(),
        )?;
        let profile = eval.probe_near_plane(world, probe, |entity, layers| {
            visibility.sees(entity, layers)
        });
        Some((profile, world_pos, elapsed))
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
        let target = frame.logical_target();
        let stamp = frame.presentation_stamp();
        let mut active_views = Vec::new();
        for view in frame.views() {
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
            // Always stage the state update (including disabled/invalid reset, FullySubmerged,
            // and Dry) so commits stay locked to published GPU submissions and re-enabling
            // cannot resurrect stale wetness history (P2-9).
            lock(&self.commits.tracker).stage(target, stamp, view.id, next);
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
        let pre_exposure = Self::pre_exposure_for_camera(world, view.camera_entity);
        self.prepared.push(
            frame,
            invocation,
            PreparedWaterLens {
                profile,
                settings: raw_settings.sanitized(),
                compact_budget,
                explicit_settings,
                target: frame.logical_target(),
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
            tracker.stage(prepared.target, prepared.stamp, view_id, next);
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
        let exposure = prepared.pre_exposure;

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
        lock(&self.commits.tracker).discard_unsubmitted();
    }

    fn clear_caches(&mut self) {
        self.prepared.clear();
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
}
