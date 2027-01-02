use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_core::{Vec2, Vec3};
use nara_ecs::Entity;
use nara_render_3d::{RenderFeature3dPrepare, ViewVisibility};
use nara_render_core::{
    RenderPresentationStamp, RenderTarget, RenderViewId,
    gpu::{
        GpuAllocationId, GpuByteBudget, GpuByteReservation, RenderBudgetPreset, WgpuRenderError,
        bind_group,
    },
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{HullProfile3d, WaterWakeAnchor3d, WaterWakeField3d};

pub(crate) type TargetKey = (RenderTarget, RenderPresentationStamp);

use crate::{
    gpu::{compute_pipeline, shader_module, texture_entry, texture_layout},
    shader::builtin::{
        WATER_WAKE_SWE, WATER_WAKE_SWE_WAKE_CLEAR_STRIPS_WORKGROUP_SIZE,
        WATER_WAKE_SWE_WAKE_PACK_READOUT_WORKGROUP_SIZE,
        WATER_WAKE_SWE_WAKE_SWE_FLUX_WORKGROUP_SIZE, WATER_WAKE_SWE_WAKE_SWE_HEIGHT_WORKGROUP_SIZE,
        dispatch,
    },
};

use super::gpu::{ARRAY_VIEW, OCEAN_FORMAT, dynamic_buffer_layout};
use crate::shallow_water::gpu::is_cacheable_allocation;

pub(super) const WAKE_LABEL: &str = "nara.world3d.water.wake_swe";
pub(super) const MAX_WAKE_VESSELS: usize = 32;
const PARAMS_SLOTS: usize = 10; // 0=clear, 1..=8=4x(flux,height), 9=pack_readout
const STATE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;
const NON_FILTERABLE: wgpu::TextureSampleType =
    wgpu::TextureSampleType::Float { filterable: false };

#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub(crate) struct WakeParams {
    pub grid: [u32; 4],         // (N, readout_N, vessel_count, pml_texels)
    pub origin_delta: [i32; 4], // (origin_x_mod, origin_z_mod, delta_x, delta_z)
    pub physics: [f32; 4],      // (dx, dt_sub, c2, damping)
    pub limits: [f32; 4],       // (viscosity, max_disp, substep_t0, substep_t1)
    pub flags: [u32; 4],        // (clear_all, substep_idx, substep_count, readout_layer)
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub(crate) struct GpuWakeVessel {
    pub prev_pos_radius: [f32; 4], // (prev_x, prev_z, draft_immersion, wake_strength)
    pub curr_pos_speed: [f32; 4],  // (curr_x, curr_z, speed_u, prop_wash)
    pub forward_length: [f32; 4],  // (fwd_x, fwd_z, half_length, half_beam)
    pub hull_shape: [f32; 4],      // (bow_power, stern_power, transom_ratio, contact_weight)
    pub impulse_flags: [f32; 4], // (vert_vel_or_plunge, kind (0=Hull,1=Capsule,2=Plunge), radius, extra)
    pub vel_xz_pad: [f32; 4],    // (vel_x, vel_z, 0, 0)
}

const _: () = {
    assert!(size_of::<WakeParams>() == 80);
    assert!(size_of::<GpuWakeVessel>() == 96);
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct WakePresetCaps {
    pub foam_resolution: u32,
    pub max_wake_resolution: u32,
    pub max_vessels: usize,
    pub max_domains: usize,
    pub budget_bytes: u64,
}

#[must_use]
pub(crate) const fn wake_preset_caps(preset: RenderBudgetPreset) -> WakePresetCaps {
    match preset {
        RenderBudgetPreset::CompactTbdr => WakePresetCaps {
            foam_resolution: 128,
            max_wake_resolution: 128,
            max_vessels: 8,
            max_domains: 1,
            budget_bytes: 2 << 20,
        },
        RenderBudgetPreset::BalancedUma => WakePresetCaps {
            foam_resolution: 256,
            max_wake_resolution: 256,
            max_vessels: 16,
            max_domains: 1,
            budget_bytes: 6 << 20,
        },
        RenderBudgetPreset::Desktop => WakePresetCaps {
            foam_resolution: 256,
            max_wake_resolution: 512,
            max_vessels: MAX_WAKE_VESSELS,
            max_domains: 2,
            budget_bytes: 20 << 20,
        },
    }
}

/// Computes floating-origin-invariant absolute `i64` texel origin for a toroidal wake domain.
#[must_use]
pub(crate) fn toroidal_origin_texel(anchor_abs_xz: [f64; 2], dx: f64, resolution: u32) -> [i64; 2] {
    let half = i64::from(resolution / 2);
    let safe_dx = if dx.is_finite() && dx > 1.0e-6 {
        dx
    } else {
        0.25
    };
    [
        (anchor_abs_xz[0] / safe_dx).floor() as i64 - half,
        (anchor_abs_xz[1] / safe_dx).floor() as i64 - half,
    ]
}

/// Computes joint CFL + 2D explicit viscous diffusion stable substep count in `1..=4` and
/// substep delta `dt_sub <= dt_stable` for frame `dt`.
/// When capped at 4 substeps, consumed frame time is clamped to `4 * dt_stable` so small domains
/// or high viscosity never exceed explicit stability limits (P1-1).
#[must_use]
pub(crate) fn wake_substeps(dt_frame: f32, dx: f32, wave_speed: f32, viscosity: f32) -> (u32, f32) {
    let dt = if dt_frame.is_finite() {
        dt_frame.clamp(0.0, 0.1)
    } else {
        0.0
    };
    if dt <= 0.0 {
        return (0, 0.0);
    }
    let safe_dx = dx.max(0.01);
    let c = wave_speed.max(0.25);
    let dt_wave = 0.45 * safe_dx / (c * std::f32::consts::SQRT_2);
    let visc = if viscosity.is_finite() && viscosity > 1.0e-6 {
        viscosity
    } else {
        0.0
    };
    let dt_visc = if visc > 0.0 {
        0.20 * safe_dx * safe_dx / visc
    } else {
        f32::INFINITY
    };
    let dt_stable = dt_wave.min(dt_visc).max(1.0e-5);
    let steps = ((dt / dt_stable).ceil() as u32).clamp(1, 4);
    let dt_sub = (dt / steps as f32).min(dt_stable);
    (steps, dt_sub)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ExtractedWakeSource {
    pub entity: Entity,
    pub prev_abs_pos: [f64; 3],
    pub abs_pos: [f64; 3],
    pub forward_xz: Vec2,
    pub velocity: Vec3,
    pub half_length: f32,
    pub half_beam: f32,
    pub draft: f32,
    pub bow_power: f32,
    pub stern_power: f32,
    pub transom_ratio: f32,
    pub wake_strength: f32,
    pub propeller_wash: f32,
    pub kind: u32, // 0=Hull, 1=Capsule, 2=Plunge
    pub radius: f32,
    pub render_layers: nara_render_data::RenderLayers,
}

impl ExtractedWakeSource {
    pub(crate) fn from_hull(
        entity: Entity,
        hull: &HullProfile3d,
        prev_abs_pos: [f64; 3],
        hull_world_pos: [f64; 3],
        forward_xz: Vec2,
        world_scale: Vec3,
        velocity: Vec3,
    ) -> Self {
        let sx = world_scale.x.clamp(0.05, 100.0);
        let sy = world_scale.y.clamp(0.05, 100.0);
        let sz = world_scale.z.clamp(0.05, 100.0);
        Self {
            entity,
            prev_abs_pos,
            abs_pos: hull_world_pos,
            forward_xz: forward_xz.try_normalize().unwrap_or(Vec2::Y),
            velocity,
            half_length: (hull.half_length * sz).max(0.25),
            half_beam: (hull.half_beam * sx).max(0.2),
            draft: ((hull.deck_y - hull.keel_y) * sy).clamp(0.2, 12.0) * 0.5,
            bow_power: hull.bow_power.clamp(0.25, 12.0),
            stern_power: hull.stern_power.clamp(0.25, 12.0),
            transom_ratio: hull.transom_ratio.clamp(0.0, 1.0),
            wake_strength: hull.wake_strength.clamp(0.0, 4.0),
            propeller_wash: hull.propeller_wash.clamp(0.0, 4.0),
            kind: 0,
            radius: (hull.half_beam * sx).max(0.25),
            render_layers: hull.render_layers,
        }
    }
}

pub(crate) fn pack_vessel_for_domain(
    src: &ExtractedWakeSource,
    prev_abs_pos: [f64; 3],
    domain_min_abs: [f64; 2],
    water_y_abs: f64,
    domain_span_m: f64,
) -> Option<GpuWakeVessel> {
    let margin = f64::from(src.half_length.max(src.radius)) + 4.0;
    let curr_x = src.abs_pos[0] - domain_min_abs[0];
    let curr_z = src.abs_pos[2] - domain_min_abs[1];
    let prev_x64 = prev_abs_pos[0] - domain_min_abs[0];
    let prev_z64 = prev_abs_pos[2] - domain_min_abs[1];
    // P2-3: cull swept hull by the union bbox of previous and current endpoints.
    let min_x = curr_x.min(prev_x64);
    let max_x = curr_x.max(prev_x64);
    let min_z = curr_z.min(prev_z64);
    let max_z = curr_z.max(prev_z64);
    if max_x < -margin
        || min_x > domain_span_m + margin
        || max_z < -margin
        || min_z > domain_span_m + margin
    {
        return None;
    }
    // P1-9: gate ALL sources (including kind=2 waterfall plunges) by 3D vertical elevation band.
    let vert_gap = (src.abs_pos[1] - water_y_abs).abs() as f32;
    let reach_y = if src.kind == 2 {
        (src.radius + 1.5).max(2.0)
    } else {
        (src.draft + src.radius + 1.5).max(1.5)
    };
    let contact = (1.0 - ((vert_gap - 0.5 * reach_y) / (0.5 * reach_y)).clamp(0.0, 1.0)).max(0.0);
    if contact <= 1.0e-4 {
        return None;
    }
    let prev_x = prev_x64 as f32;
    let prev_z = prev_z64 as f32;
    // P2-2: keep true hull bow axis independent of velocity, and normalize real velocity before clamping.
    let horiz_vel = Vec2::new(
        if src.velocity.x.is_finite() {
            src.velocity.x
        } else {
            0.0
        },
        if src.velocity.z.is_finite() {
            src.velocity.z
        } else {
            0.0
        },
    );
    let raw_speed = horiz_vel.length();
    let clamped_speed = raw_speed.clamp(0.0, 40.0);
    let clamped_vel = if raw_speed > 1.0e-5 {
        (horiz_vel / raw_speed) * clamped_speed
    } else {
        Vec2::ZERO
    };
    let fwd = src.forward_xz.try_normalize().unwrap_or(Vec2::Y);
    Some(GpuWakeVessel {
        prev_pos_radius: [prev_x, prev_z, src.draft, src.wake_strength],
        curr_pos_speed: [
            curr_x as f32,
            curr_z as f32,
            clamped_speed,
            src.propeller_wash,
        ],
        forward_length: [fwd.x, fwd.y, src.half_length, src.half_beam],
        hull_shape: [src.bow_power, src.stern_power, src.transom_ratio, contact],
        impulse_flags: [
            if src.velocity.y.is_finite() {
                src.velocity.y
            } else {
                0.0
            },
            src.kind as f32,
            src.radius,
            0.0,
        ],
        vel_xz_pad: [clamped_vel.x, clamped_vel.y, 0.0, 0.0],
    })
}

pub(in crate::water) fn step_layout_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    let compute = wgpu::ShaderStages::COMPUTE;
    [
        dynamic_buffer_layout(
            0,
            compute,
            wgpu::BufferBindingType::Uniform,
            size_of::<WakeParams>(),
        ),
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: compute,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<GpuWakeVessel>() as u64),
            },
            count: None,
        },
        texture_layout(2, compute, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        wgpu::BindGroupLayoutEntry {
            binding: 3,
            visibility: compute,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: STATE_FORMAT,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        },
    ]
}

fn readout_layout_entries() -> [wgpu::BindGroupLayoutEntry; 3] {
    let compute = wgpu::ShaderStages::COMPUTE;
    [
        dynamic_buffer_layout(
            0,
            compute,
            wgpu::BufferBindingType::Uniform,
            size_of::<WakeParams>(),
        ),
        texture_layout(2, compute, NON_FILTERABLE, wgpu::TextureViewDimension::D2),
        wgpu::BindGroupLayoutEntry {
            binding: 4,
            visibility: compute,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: OCEAN_FORMAT,
                view_dimension: ARRAY_VIEW,
            },
            count: None,
        },
    ]
}

pub(super) struct WakeCompute {
    pub(super) step_layout: wgpu::BindGroupLayout,
    pub(super) readout_layout: wgpu::BindGroupLayout,
    clear_pipeline: wgpu::ComputePipeline,
    flux_pipeline: wgpu::ComputePipeline,
    height_pipeline: wgpu::ComputePipeline,
    readout_pipeline: wgpu::ComputePipeline,
    params_stride: u32,
}

impl WakeCompute {
    pub(super) fn admit(
        device: nara_render_core::gpu::PipelineDevice<'_>,
    ) -> Result<(), WgpuRenderError> {
        nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            WAKE_LABEL,
            &[&step_layout_entries()],
            WATER_WAKE_SWE_WAKE_SWE_FLUX_WORKGROUP_SIZE,
            0,
        )?;
        nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            WAKE_LABEL,
            &[&readout_layout_entries()],
            WATER_WAKE_SWE_WAKE_PACK_READOUT_WORKGROUP_SIZE,
            0,
        )
    }

    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let step_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_water_wake_step_layout"),
            entries: &step_layout_entries(),
        });
        let readout_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_water_wake_readout_layout"),
            entries: &readout_layout_entries(),
        });
        let step_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_water_wake_step_pl"),
            bind_group_layouts: &[Some(&step_layout)],
            immediate_size: 0,
        });
        let readout_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_water_wake_readout_pl"),
            bind_group_layouts: &[Some(&readout_layout)],
            immediate_size: 0,
        });
        let shader = shader_module(device, WAKE_LABEL, WATER_WAKE_SWE());
        let align = device.limits().min_uniform_buffer_offset_alignment.max(16) as usize;
        let params_stride = size_of::<WakeParams>().next_multiple_of(align) as u32;
        Self {
            step_layout,
            readout_layout,
            clear_pipeline: compute_pipeline(
                device,
                cache,
                &shader,
                Some(&step_pl),
                "wake_clear_strips",
            ),
            flux_pipeline: compute_pipeline(
                device,
                cache,
                &shader,
                Some(&step_pl),
                "wake_swe_flux",
            ),
            height_pipeline: compute_pipeline(
                device,
                cache,
                &shader,
                Some(&step_pl),
                "wake_swe_height",
            ),
            readout_pipeline: compute_pipeline(
                device,
                cache,
                &shader,
                Some(&readout_pl),
                "wake_pack_readout",
            ),
            params_stride,
        }
    }
}

/// Cache key for resident 2D SWE wake domains. Entity-anchored wakes share one domain across
/// all views so multi-view rendering steps the SWE simulation once per frame and packs each
/// view's readout from the shared state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WakeDomainKey {
    Camera(RenderViewId, Entity),
    Entity(Entity),
}

impl WakeDomainKey {
    #[must_use]
    pub(crate) const fn for_surface(
        anchor: WaterWakeAnchor3d,
        view: RenderViewId,
        entity: Entity,
    ) -> Self {
        match anchor {
            WaterWakeAnchor3d::Camera => Self::Camera(view, entity),
            WaterWakeAnchor3d::Entity => Self::Entity(entity),
        }
    }
}

/// Per-target staged mutations for a [`WakeDomainGpu`] so `TargetsBusy` encoder discards,
/// aborted submissions, or transient upload errors roll back strictly the failed target without
/// corrupting sibling targets or committed toroidal origin / initialization state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WakeStagedEntry {
    pub(crate) target: TargetKey,
    pub(crate) origin_texel: Option<[i64; 2]>,
    pub(crate) initialized: Option<bool>,
    pub(crate) touched: bool,
    pub(crate) stepped: bool,
}

impl WakeStagedEntry {
    const fn new(target: TargetKey) -> Self {
        Self {
            target,
            origin_texel: None,
            initialized: None,
            touched: false,
            stepped: false,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WakeDomainLifecycle {
    pub(crate) origin_texel: [i64; 2],
    pub(crate) initialized: bool,
    pub(crate) last_use: u64,
    pub(crate) staged: Vec<WakeStagedEntry>,
}

impl WakeDomainLifecycle {
    #[must_use]
    pub(crate) fn new(frame: u64) -> Self {
        Self {
            origin_texel: [0, 0],
            initialized: false,
            last_use: frame,
            staged: Vec::new(),
        }
    }

    fn entry_mut(&mut self, target: TargetKey) -> &mut WakeStagedEntry {
        if let Some(pos) = self.staged.iter().position(|e| e.target == target) {
            return &mut self.staged[pos];
        }
        self.staged.push(WakeStagedEntry::new(target));
        self.staged.last_mut().expect("pushed wake staged entry")
    }

    #[must_use]
    pub(crate) fn effective_origin(&self) -> [i64; 2] {
        self.staged
            .iter()
            .rev()
            .find_map(|e| e.origin_texel)
            .unwrap_or(self.origin_texel)
    }

    #[must_use]
    pub(crate) fn effective_initialized(&self) -> bool {
        self.staged
            .iter()
            .rev()
            .find_map(|e| e.initialized)
            .unwrap_or(self.initialized)
    }

    #[must_use]
    pub(crate) fn is_stepped(&self) -> bool {
        self.staged.iter().any(|e| e.stepped)
    }

    #[must_use]
    pub(crate) fn is_touched(&self) -> bool {
        self.staged.iter().any(|e| e.touched)
    }

    #[must_use]
    pub(crate) fn effective_last_use(&self, current_frame: u64) -> u64 {
        if self.is_touched() {
            current_frame
        } else {
            self.last_use
        }
    }

    /// Plans toroidal scroll/reset deltas for this submission. When an entity-anchored wake was
    /// already stepped (`substeps > 0`) by an earlier view in the same submission, returns
    /// `run_sim = false` so the caller skips simulation and only packs the readout layer.
    #[must_use]
    pub(crate) fn plan_step(
        &self,
        target_origin: [i64; 2],
        n: u32,
        camera_reset: bool,
    ) -> (bool, i64, i64, bool, [i64; 2]) {
        if self.is_stepped() {
            return (false, 0, 0, false, self.effective_origin());
        }
        let (dx_t, dz_t, clear_all) = if !self.effective_initialized() || camera_reset {
            (0i64, 0i64, true)
        } else {
            let prev = self.effective_origin();
            let dx_t = target_origin[0] - prev[0];
            let dz_t = target_origin[1] - prev[1];
            let full = dx_t.abs() >= i64::from(n) || dz_t.abs() >= i64::from(n);
            (dx_t, dz_t, full)
        };
        (true, dx_t, dz_t, clear_all, target_origin)
    }

    pub(crate) fn mark_stepped(
        &mut self,
        target: TargetKey,
        origin_texel: [i64; 2],
        stepped: bool,
    ) {
        let entry = self.entry_mut(target);
        entry.origin_texel = Some(origin_texel);
        entry.initialized = Some(true);
        entry.touched = true;
        if stepped {
            entry.stepped = true;
        }
    }

    pub(crate) fn touch(&mut self, target: TargetKey) {
        self.entry_mut(target).touched = true;
    }

    pub(crate) fn clear_stepped(&mut self) {
        for entry in &mut self.staged {
            entry.stepped = false;
        }
    }

    pub(crate) fn finish_target(&mut self, target: TargetKey, submitted: bool, frame: u64) {
        self.staged.retain(|entry| {
            if entry.target != target {
                return true;
            }
            if submitted {
                if let Some(origin) = entry.origin_texel {
                    self.origin_texel = origin;
                }
                if let Some(init) = entry.initialized {
                    self.initialized = init;
                }
                if entry.touched {
                    self.last_use = frame;
                }
            }
            false
        });
    }

    pub(crate) fn discard_unsubmitted(&mut self) {
        self.staged.clear();
    }
}

/// Decides whether a wake source contributes to a surface's 2D SWE wake domain.
/// Entity-anchored wakes simulate a world-physical fluid domain shared across all views, so
/// vessels are filtered strictly by world-physical `RenderLayers` intersection (preventing a
/// probe or reflection camera's `ViewVisibility` from starving/poisoning the shared wake).
/// Camera-anchored wakes are already per-view and honor `view_vis.sees(...)`.
#[must_use]
pub(crate) fn wake_vessel_accepted(
    anchor: WaterWakeAnchor3d,
    view_vis: &ViewVisibility,
    surface_layers: RenderLayers,
    vessel_entity: Entity,
    vessel_layers: RenderLayers,
) -> bool {
    if !vessel_layers.intersects(surface_layers) {
        return false;
    }
    match anchor {
        WaterWakeAnchor3d::Entity => true,
        WaterWakeAnchor3d::Camera => view_vis.sees(vessel_entity, vessel_layers),
    }
}

/// Filters, packs, and deterministically selects the nearest `max_vessels` wake sources by
/// `(dist_sq, entity)` relative to `anchor_abs_xz` before truncation (10B-7).
#[allow(clippy::too_many_arguments)]
pub(crate) fn select_domain_vessels(
    sources: &[ExtractedWakeSource],
    anchor_abs_xz: [f64; 2],
    domain_min_abs: [f64; 2],
    water_y_abs: f64,
    domain_span_m: f64,
    max_vessels: usize,
    mut accept: impl FnMut(&ExtractedWakeSource) -> bool,
    candidates: &mut Vec<(f64, Entity, GpuWakeVessel)>,
    out: &mut Vec<GpuWakeVessel>,
) {
    candidates.clear();
    out.clear();
    if max_vessels == 0 {
        return;
    }
    for src in sources {
        if !accept(src) {
            continue;
        }
        if let Some(packed) = pack_vessel_for_domain(
            src,
            src.prev_abs_pos,
            domain_min_abs,
            water_y_abs,
            domain_span_m,
        ) {
            let dx = src.abs_pos[0] - anchor_abs_xz[0];
            let dz = src.abs_pos[2] - anchor_abs_xz[1];
            let dist_sq = dx * dx + dz * dz;
            let key_dist = if dist_sq.is_finite() {
                dist_sq
            } else {
                f64::INFINITY
            };
            candidates.push((key_dist, src.entity, packed));
        }
    }
    let cmp = |a: &(f64, Entity, GpuWakeVessel), b: &(f64, Entity, GpuWakeVessel)| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| {
                a.2.curr_pos_speed[0]
                    .to_bits()
                    .cmp(&b.2.curr_pos_speed[0].to_bits())
            })
            .then_with(|| {
                a.2.curr_pos_speed[1]
                    .to_bits()
                    .cmp(&b.2.curr_pos_speed[1].to_bits())
            })
    };
    if candidates.len() > max_vessels {
        candidates.select_nth_unstable_by(max_vessels, cmp);
        candidates.truncate(max_vessels);
    }
    candidates.sort_unstable_by(cmp);
    out.extend(candidates.iter().map(|(_, _, packed)| *packed));
}

#[must_use]
pub(crate) fn should_upload_wake_vessels(
    run_sim: bool,
    substeps: u32,
    vessel_count: usize,
) -> bool {
    run_sim && substeps > 0 && vessel_count > 0
}

pub(super) struct WakeDomainGpu {
    pub(super) resolution: u32,
    pub(super) lifecycle: WakeDomainLifecycle,
    pub(super) reservation: GpuByteReservation,
    state_a_tex: wgpu::Texture,
    state_b_tex: wgpu::Texture,
    state_a_view: wgpu::TextureView,
    params_buf: wgpu::Buffer,
    vessels_buf: wgpu::Buffer,
    bg_a_to_b: wgpu::BindGroup,
    bg_b_to_a: wgpu::BindGroup,
    readout_groups: HashMap<GpuAllocationId, wgpu::BindGroup>,
    params_scratch: Vec<u8>,
}

impl WakeDomainGpu {
    pub(super) fn bytes(resolution: u32) -> u64 {
        // 2 * N^2 * 16 B (Rgba32Float ping-pong) + small resident params/vessels buffers.
        2 * u64::from(resolution) * u64::from(resolution) * 16 + 8192
    }

    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &WakeCompute,
        resolution: u32,
        frame: u64,
        reservation: GpuByteReservation,
    ) -> Self {
        let make_state = |gpu: &mut RenderFeature3dPrepare<'_, '_>, label: &str| {
            gpu.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: resolution,
                    height: resolution,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: STATE_FORMAT,
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let state_a_tex = make_state(gpu, "nara_water_wake_state_a");
        let state_b_tex = make_state(gpu, "nara_water_wake_state_b");
        let state_a_view = state_a_tex.create_view(&Default::default());
        let state_b_view = state_b_tex.create_view(&Default::default());
        let params_bytes = compute.params_stride as u64 * PARAMS_SLOTS as u64;
        let params_buf = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_water_wake_params"),
            size: params_bytes,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let vessels_buf = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_water_wake_vessels"),
            size: (MAX_WAKE_VESSELS * size_of::<GpuWakeVessel>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let param_binding = wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer: &params_buf,
            offset: 0,
            size: wgpu::BufferSize::new(size_of::<WakeParams>() as u64),
        });
        let bg_a_to_b = bind_group(
            gpu.device(),
            "nara_water_wake_a_to_b",
            &compute.step_layout,
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: param_binding.clone(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: vessels_buf.as_entire_binding(),
                },
                texture_entry(2, &state_a_view),
                texture_entry(3, &state_b_view),
            ],
        );
        let bg_b_to_a = bind_group(
            gpu.device(),
            "nara_water_wake_b_to_a",
            &compute.step_layout,
            &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: param_binding,
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: vessels_buf.as_entire_binding(),
                },
                texture_entry(2, &state_b_view),
                texture_entry(3, &state_a_view),
            ],
        );
        Self {
            resolution,
            lifecycle: WakeDomainLifecycle::new(frame),
            reservation,
            state_a_tex,
            state_b_tex,
            state_a_view,
            params_buf,
            vessels_buf,
            bg_a_to_b,
            bg_b_to_a,
            readout_groups: HashMap::new(),
            params_scratch: vec![0u8; params_bytes as usize],
        }
    }
}

pub(super) struct WakeStepInput<'a> {
    pub(super) cfg: &'a WaterWakeField3d,
    pub(super) anchor_abs_xz: [f64; 2],
    pub(super) dt_frame: f32,
    pub(super) reset_geometry: bool,
    pub(super) vessels: &'a [GpuWakeVessel],
    pub(super) readout_view: &'a wgpu::TextureView,
    pub(super) readout_id: GpuAllocationId,
    pub(super) readout_res: u32,
    pub(super) readout_layer: u32,
}

impl WakeDomainGpu {
    pub(super) fn step_and_pack(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &WakeCompute,
        input: WakeStepInput<'_>,
    ) -> Result<[f64; 4], WgpuRenderError> {
        let cfg = input.cfg.sanitized();
        let anchor_abs_xz = input.anchor_abs_xz;
        let dt_frame = input.dt_frame;
        let reset_geometry = input.reset_geometry;
        let vessels = input.vessels;
        let readout_view = input.readout_view;
        let readout_id = input.readout_id;
        let readout_res = input.readout_res;
        let readout_layer = input.readout_layer;
        let n = self.resolution;
        let dx = f64::from(cfg.domain_size_m) / f64::from(n);
        let target_origin = toroidal_origin_texel(anchor_abs_xz, dx, n);
        let camera_reset = reset_geometry && cfg.anchor == WaterWakeAnchor3d::Camera;
        let (run_sim, delta_x, delta_z, clear_all, active_origin) =
            self.lifecycle.plan_step(target_origin, n, camera_reset);
        let origin_mod = [
            active_origin[0].rem_euclid(i64::from(n)) as i32,
            active_origin[1].rem_euclid(i64::from(n)) as i32,
        ];
        let needs_clear = run_sim && (clear_all || delta_x != 0 || delta_z != 0);
        let (substeps, dt_sub) = if run_sim {
            wake_substeps(dt_frame, dx as f32, cfg.wave_speed, cfg.viscosity)
        } else {
            (0, 0.0)
        };
        let pml = cfg.resolved_pml_texels(n);
        let vessel_count = vessels.len().min(MAX_WAKE_VESSELS) as u32;

        // 10B-7: skip vessels_buf upload when paused (substeps == 0), empty, or readout-only.
        let v_upload = if should_upload_wake_vessels(run_sim, substeps, vessel_count as usize) {
            let vessel_bytes: &[u8] = bytemuck::cast_slice(&vessels[..vessel_count as usize]);
            Some((
                gpu.upload_buffer(
                    "nara_water_wake_vessels_upload",
                    wgpu::BufferUsages::COPY_SRC,
                    vessel_bytes,
                )?,
                vessel_bytes.len() as u64,
            ))
        } else {
            None
        };

        // Pack uniform slots for this submission (readout-only peers only update slot 9).
        let stride = compute.params_stride as usize;
        let base_params = WakeParams {
            grid: [n, readout_res, vessel_count, pml],
            origin_delta: [
                origin_mod[0],
                origin_mod[1],
                delta_x.clamp(-i64::from(n), i64::from(n)) as i32,
                delta_z.clamp(-i64::from(n), i64::from(n)) as i32,
            ],
            physics: [
                dx as f32,
                dt_sub,
                cfg.wave_speed * cfg.wave_speed,
                cfg.damping,
            ],
            limits: [cfg.viscosity, cfg.max_displacement, 0.0, 1.0],
            flags: [u32::from(clear_all), 0, substeps, readout_layer],
        };
        let p_upload = if run_sim {
            let write_slot = |scratch: &mut [u8], slot: usize, p: &WakeParams| {
                let start = slot * stride;
                scratch[start..start + size_of::<WakeParams>()]
                    .copy_from_slice(bytemuck::bytes_of(p));
            };
            write_slot(&mut self.params_scratch, 0, &base_params);
            for k in 0..substeps {
                let t0 = k as f32 / substeps.max(1) as f32;
                let t1 = (k + 1) as f32 / substeps.max(1) as f32;
                let mut p = base_params;
                p.limits[2] = t0;
                p.limits[3] = t1;
                p.flags[1] = k;
                write_slot(&mut self.params_scratch, 1 + (k as usize) * 2, &p);
                write_slot(&mut self.params_scratch, 2 + (k as usize) * 2, &p);
            }
            write_slot(&mut self.params_scratch, 9, &base_params);
            let p_src = gpu.upload_buffer(
                "nara_water_wake_params_upload",
                wgpu::BufferUsages::COPY_SRC,
                &self.params_scratch,
            )?;
            (p_src, 0u64, self.params_scratch.len() as u64)
        } else {
            let p_src = gpu.upload_buffer(
                "nara_water_wake_readout_params_upload",
                wgpu::BufferUsages::COPY_SRC,
                bytemuck::bytes_of(&base_params),
            )?;
            (p_src, (9 * stride) as u64, size_of::<WakeParams>() as u64)
        };

        // All fallible uploads succeeded before touching command encoder or staged lifecycle.
        if let Some((v_src, v_len)) = v_upload {
            gpu.encoder()
                .copy_buffer_to_buffer(&v_src, 0, &self.vessels_buf, 0, v_len);
        }
        gpu.encoder().copy_buffer_to_buffer(
            &p_upload.0,
            0,
            &self.params_buf,
            p_upload.1,
            p_upload.2,
        );

        gpu.retain_for_submission(self.reservation.clone());

        let [wg_x, wg_y, wg_z] = dispatch::dispatch_workgroups_2d(
            [n, n],
            WATER_WAKE_SWE_WAKE_CLEAR_STRIPS_WORKGROUP_SIZE,
        );

        if needs_clear {
            gpu.record_scope("world.water.wake_clear", |gpu| {
                let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("nara_water_wake_clear"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(&compute.clear_pipeline);
                pass.set_bind_group(0, &self.bg_a_to_b, &[0]);
                pass.dispatch_workgroups(wg_x, wg_y, wg_z);
            });
            gpu.encoder().copy_texture_to_texture(
                self.state_b_tex.as_image_copy(),
                self.state_a_tex.as_image_copy(),
                self.state_a_tex.size(),
            );
        }

        self.readout_groups
            .retain(|id, _| is_cacheable_allocation(Some(*id)));
        let param_binding = wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer: &self.params_buf,
            offset: 0,
            size: wgpu::BufferSize::new(size_of::<WakeParams>() as u64),
        });
        let create_readout_bg = || {
            bind_group(
                gpu.device(),
                "nara_water_wake_readout",
                &compute.readout_layout,
                &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: param_binding.clone(),
                    },
                    texture_entry(2, &self.state_a_view),
                    texture_entry(4, readout_view),
                ],
            )
        };
        let readout_bg = if is_cacheable_allocation(Some(readout_id)) {
            self.readout_groups
                .entry(readout_id)
                .or_insert_with(create_readout_bg)
                .clone()
        } else {
            create_readout_bg()
        };

        let [fx, fy, fz] =
            dispatch::dispatch_workgroups_2d([n, n], WATER_WAKE_SWE_WAKE_SWE_FLUX_WORKGROUP_SIZE);
        let [hx, hy, hz] =
            dispatch::dispatch_workgroups_2d([n, n], WATER_WAKE_SWE_WAKE_SWE_HEIGHT_WORKGROUP_SIZE);
        let [rx, ry, rz] = dispatch::dispatch_workgroups_2d(
            [readout_res, readout_res],
            WATER_WAKE_SWE_WAKE_PACK_READOUT_WORKGROUP_SIZE,
        );

        gpu.record_scope("world.water.wake_swe", |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_water_wake_swe"),
                timestamp_writes: None,
            });
            for k in 0..substeps {
                let flux_off = (1 + k * 2) * compute.params_stride;
                let height_off = (2 + k * 2) * compute.params_stride;
                pass.set_pipeline(&compute.flux_pipeline);
                pass.set_bind_group(0, &self.bg_a_to_b, &[flux_off]);
                pass.dispatch_workgroups(fx, fy, fz);

                pass.set_pipeline(&compute.height_pipeline);
                pass.set_bind_group(0, &self.bg_b_to_a, &[height_off]);
                pass.dispatch_workgroups(hx, hy, hz);
            }
            pass.set_pipeline(&compute.readout_pipeline);
            pass.set_bind_group(0, &readout_bg, &[9 * compute.params_stride]);
            pass.dispatch_workgroups(rx, ry, rz);
        });

        let packet = gpu.frame_packet();
        let target_key = (packet.target().logical_id(), packet.presentation_stamp());
        if run_sim {
            self.lifecycle
                .mark_stepped(target_key, active_origin, substeps > 0);
        } else {
            self.lifecycle.touch(target_key);
        }

        let min_x = active_origin[0] as f64 * dx;
        let min_z = active_origin[1] as f64 * dx;
        let inv_span = (f64::from(cfg.domain_size_m)).recip();
        Ok([min_x, min_z, inv_span, inv_span])
    }
}

pub(super) struct WakeDomainPool {
    pub(super) budget: GpuByteBudget,
    pub(super) domains: HashMap<WakeDomainKey, WakeDomainGpu>,
}

impl WakeDomainPool {
    pub(super) fn new(limit_bytes: u64) -> Self {
        Self {
            budget: GpuByteBudget::new(limit_bytes),
            domains: HashMap::new(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.domains.clear();
    }

    pub(super) fn clear_stepped(&mut self) {
        for dom in self.domains.values_mut() {
            dom.lifecycle.clear_stepped();
        }
    }

    pub(super) fn finish_target(
        &mut self,
        target: TargetKey,
        submitted: bool,
        committed_frame: u64,
    ) {
        for dom in self.domains.values_mut() {
            dom.lifecycle
                .finish_target(target, submitted, committed_frame);
        }
    }

    pub(super) fn finish_frame(&mut self, submitted: bool, committed_frame: u64) {
        if submitted {
            for dom in self.domains.values_mut() {
                dom.lifecycle.clear_stepped();
            }
            let next_frame = committed_frame.saturating_add(1);
            self.prune_idle(next_frame, crate::GpuRetentionPolicy::TRANSIENT);
        } else {
            for dom in self.domains.values_mut() {
                dom.lifecycle.discard_unsubmitted();
            }
        }
    }

    pub(super) fn prune_idle(&mut self, frame: u64, policy: crate::GpuRetentionPolicy) {
        self.domains
            .retain(|_, dom| !policy.expired(frame, dom.lifecycle.effective_last_use(frame)));
    }

    fn evict_idle_for_budget(&mut self, needed_bytes: u64) {
        while self.budget.limit().saturating_sub(self.budget.used()) < needed_bytes {
            let victim = self
                .domains
                .iter()
                .filter(|(_, dom)| !dom.lifecycle.is_touched())
                .min_by_key(|(_, dom)| dom.lifecycle.last_use)
                .map(|(&key, _)| key);
            let Some(victim) = victim else {
                break;
            };
            self.domains.remove(&victim);
        }
    }

    pub(super) fn get_or_create(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &WakeCompute,
        key: WakeDomainKey,
        resolution: u32,
        frame: u64,
    ) -> Option<&mut WakeDomainGpu> {
        let packet = gpu.frame_packet();
        let target_key = (packet.target().logical_id(), packet.presentation_stamp());
        if self
            .domains
            .get(&key)
            .is_some_and(|dom| dom.resolution != resolution)
        {
            self.domains.remove(&key);
        }
        if !self.domains.contains_key(&key) {
            let bytes = WakeDomainGpu::bytes(resolution);
            self.evict_idle_for_budget(bytes);
            let reservation = self.budget.reserve(bytes)?;
            self.domains.insert(
                key,
                WakeDomainGpu::new(gpu, compute, resolution, frame, reservation),
            );
        }
        let dom = self.domains.get_mut(&key)?;
        dom.lifecycle.touch(target_key);
        Some(dom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webgpu_core_wake_swe_layouts() {
        for (name, entries, peak) in [
            ("wake_swe_step", step_layout_entries().as_slice(), (1, 1)),
            (
                "wake_swe_readout",
                readout_layout_entries().as_slice(),
                (0, 1),
            ),
        ] {
            nara_render_core::gpu::adapter_matrix::check(
                nara_render_core::gpu::PipelineTarget::Compute,
                &[entries],
                peak,
                "Restricted-1",
            );
            nara_render_3d::assert_webgpu_core_layout(name, &[entries]);
        }
    }

    #[test]
    fn floating_origin_i64_toroidal_scroll_is_bit_invariant_across_rebases() {
        let dx = 64.0_f64 / 256.0;
        let n = 256u32;
        let local_before = [12.345_f64, -7.891_f64];
        let origin_before = [100_000.0_f64, -250_000.0_f64];
        let abs_before = [
            origin_before[0] + local_before[0],
            origin_before[1] + local_before[1],
        ];
        // Rebase shifts local coordinates by delta and adds delta to accumulated_offset.
        let rebase_delta = [4096.0_f64, -8192.0_f64];
        let local_after = [
            local_before[0] - rebase_delta[0],
            local_before[1] - rebase_delta[1],
        ];
        let origin_after = [
            origin_before[0] + rebase_delta[0],
            origin_before[1] + rebase_delta[1],
        ];
        let abs_after = [
            origin_after[0] + local_after[0],
            origin_after[1] + local_after[1],
        ];
        let t_before = toroidal_origin_texel(abs_before, dx, n);
        let t_after = toroidal_origin_texel(abs_after, dx, n);
        assert_eq!(
            [t_after[0] - t_before[0], t_after[1] - t_before[1]],
            [0, 0],
            "rebase must produce zero toroidal texel shift"
        );
    }

    #[test]
    fn pml_sponge_attenuates_outgoing_wake_reflection_below_two_percent() {
        // Exact CPU mirror of water_wake_swe.wesl's symplectic Arakawa C-grid + cubic PML.
        let n = 128usize;
        let pml = 16usize;
        let dx = 0.5_f32;
        let c = 3.5_f32;
        let c2 = c * c;
        let mu = 0.0_f32; // Zero interior damping so attenuation is strictly PML absorption.
        let dt = 0.40 * dx / (c * std::f32::consts::SQRT_2);
        let sigma_max = 4.0 * c / (pml as f32 * dx);

        let sigma = |i: usize, j: usize| -> f32 {
            let d = i.min(n - 1 - i).min(j).min(n - 1 - j);
            if d >= pml {
                return 0.0;
            }
            let m = (pml - d) as f32 / pml as f32;
            sigma_max * m * m * m
        };

        let mut eta = vec![0.0_f32; n * n];
        let mut qx = vec![0.0_f32; n * n];
        let mut qz = vec![0.0_f32; n * n];
        // Initialize a crisp centered Gaussian pulse.
        let center = (n / 2) as f32;
        for j in 0..n {
            for i in 0..n {
                let rx = (i as f32 - center) * dx;
                let rz = (j as f32 - center) * dx;
                eta[j * n + i] = (-((rx * rx + rz * rz) / 4.0)).exp();
            }
        }
        let peak_initial = eta.iter().copied().fold(0.0_f32, f32::max);
        assert!((peak_initial - 1.0).abs() < 1e-4);

        // Run long enough for the wave front (radius ~32 m) to traverse and exit the PML (~24 s -> ~480 steps).
        for _ in 0..480 {
            let mut next_qx = qx.clone();
            let mut next_qz = qz.clone();
            for j in 0..n {
                for i in 0..n {
                    let idx = j * n + i;
                    let e = eta[j * n + (i + 1).min(n - 1)];
                    let s = eta[(j + 1).min(n - 1) * n + i];
                    let damp = 1.0 / (1.0 + dt * (mu + sigma(i, j)));
                    next_qx[idx] = (qx[idx] - dt * c2 * (e - eta[idx]) / dx) * damp;
                    next_qz[idx] = (qz[idx] - dt * c2 * (s - eta[idx]) / dx) * damp;
                }
            }
            qx = next_qx;
            qz = next_qz;
            let mut next_eta = eta.clone();
            for j in 0..n {
                for i in 0..n {
                    let idx = j * n + i;
                    let w = qx[j * n + i.saturating_sub(1)];
                    let nn = qz[j.saturating_sub(1) * n + i];
                    let damp = 1.0 / (1.0 + dt * (0.35 * mu + sigma(i, j)));
                    let div = (qx[idx] - w + qz[idx] - nn) / dx;
                    next_eta[idx] = (eta[idx] - dt * div) * damp;
                }
            }
            eta = next_eta;
        }

        // Check reflected residual inside the interior region strictly inside the PML.
        let mut max_interior = 0.0_f32;
        for j in pml..(n - pml) {
            for i in pml..(n - pml) {
                let v = eta[j * n + i];
                assert!(v.is_finite(), "non-finite wake eta");
                max_interior = max_interior.max(v.abs());
            }
        }
        assert!(
            max_interior < 0.02 * peak_initial,
            "PML reflection exceeded 2%: residual={max_interior} peak={peak_initial}"
        );
    }

    #[test]
    fn p1_1_joint_cfl_and_viscous_diffusion_stability_never_blows_up() {
        // Counterexample 1: small domain (4m / 256 -> dx=0.015625), c=3.5, visc=0.03, dt=1/60.
        let dx_small = 4.0_f32 / 256.0;
        let (steps1, dt1) = wake_substeps(1.0 / 60.0, dx_small, 3.5, 0.03);
        assert_eq!(steps1, 4);
        let cfl1 = 3.5 * std::f32::consts::SQRT_2 * dt1 / dx_small;
        let diff1 = 0.03 * dt1 / (dx_small * dx_small);
        assert!(cfl1 <= 0.451, "CFL exceeded stability: {cfl1}");
        assert!(diff1 <= 0.201, "viscous diffusion exceeded 0.20: {diff1}");

        // Counterexample 2: default 64m / 256 (dx=0.25), high viscosity=4.0, dt=1/60.
        let dx_std = 64.0_f32 / 256.0;
        let (steps2, dt2) = wake_substeps(1.0 / 60.0, dx_std, 3.5, 4.0);
        assert_eq!(steps2, 4);
        let diff2 = 4.0 * dt2 / (dx_std * dx_std);
        assert!(diff2 <= 0.201, "high-visc diffusion exceeded 0.20: {diff2}");

        // Verify explicit 2D viscous diffusion + wave step remains strictly bounded over 60 steps.
        let n = 32usize;
        let mut eta = vec![0.0_f32; n * n];
        let mut qx = vec![0.0_f32; n * n];
        let mut qz = vec![0.0_f32; n * n];
        qx[(n / 2) * n + (n / 2)] = 1.0;
        let c2 = 3.5_f32 * 3.5;
        let visc = 4.0_f32;
        for _ in 0..60 {
            let mut nqx = qx.clone();
            let mut nqz = qz.clone();
            for j in 1..(n - 1) {
                for i in 1..(n - 1) {
                    let idx = j * n + i;
                    let lap_x = (qx[idx + 1] + qx[idx - 1] + qx[idx + n] + qx[idx - n]
                        - 4.0 * qx[idx])
                        / (dx_std * dx_std);
                    let lap_z = (qz[idx + 1] + qz[idx - 1] + qz[idx + n] + qz[idx - n]
                        - 4.0 * qz[idx])
                        / (dx_std * dx_std);
                    nqx[idx] =
                        qx[idx] + dt2 * (-c2 * (eta[idx + 1] - eta[idx]) / dx_std + visc * lap_x);
                    nqz[idx] =
                        qz[idx] + dt2 * (-c2 * (eta[idx + n] - eta[idx]) / dx_std + visc * lap_z);
                }
            }
            qx = nqx;
            qz = nqz;
            let mut neta = eta.clone();
            for j in 1..(n - 1) {
                for i in 1..(n - 1) {
                    let idx = j * n + i;
                    let div = (qx[idx] - qx[idx - 1] + qz[idx] - qz[idx - n]) / dx_std;
                    neta[idx] = eta[idx] - dt2 * div;
                }
            }
            eta = neta;
        }
        let max_q = qx
            .iter()
            .chain(&qz)
            .copied()
            .map(f32::abs)
            .fold(0.0_f32, f32::max);
        assert!(
            max_q.is_finite() && max_q <= 1.05,
            "viscous SWE step blew up: max_q={max_q}"
        );
    }

    #[test]
    fn p1_2_wake_readout_mapping_aligns_center_impulse_across_all_ratios() {
        // Exact CPU mirror of water_wake_swe.wesl::wake_pack_readout for 64/128/256/512 -> 256.
        let out_n = 256usize;
        for sim_n in [64usize, 128, 256, 512] {
            let mut sim = vec![0.0_f32; sim_n * sim_n];
            let c_lo = sim_n / 2 - 1;
            let c_hi = sim_n / 2;
            for &cy in &[c_lo, c_hi] {
                for &cx in &[c_lo, c_hi] {
                    sim[cy * sim_n + cx] = 1.0;
                }
            }
            let sample_out = |ox: usize, oy: usize| -> f32 {
                if sim_n < out_n {
                    let u = (ox as f32 + 0.5) / out_n as f32;
                    let v = (oy as f32 + 0.5) / out_n as f32;
                    let sx = u * sim_n as f32 - 0.5;
                    let sy = v * sim_n as f32 - 0.5;
                    let bx = sx.floor() as isize;
                    let by = sy.floor() as isize;
                    let fx = sx - bx as f32;
                    let fy = sy - by as f32;
                    let load = |ix: isize, iy: isize| {
                        let cx = ix.clamp(0, sim_n as isize - 1) as usize;
                        let cy = iy.clamp(0, sim_n as isize - 1) as usize;
                        sim[cy * sim_n + cx]
                    };
                    let v00 = load(bx, by);
                    let v10 = load(bx + 1, by);
                    let v01 = load(bx, by + 1);
                    let v11 = load(bx + 1, by + 1);
                    let top = v00 + (v10 - v00) * fx;
                    let bot = v01 + (v11 - v01) * fx;
                    top + (bot - top) * fy
                } else {
                    let scale = sim_n / out_n;
                    let mut sum = 0.0_f32;
                    for dy in 0..scale {
                        for dx in 0..scale {
                            sum += sim[(oy * scale + dy) * sim_n + (ox * scale + dx)];
                        }
                    }
                    sum / (scale * scale) as f32
                }
            };
            let center_val = sample_out(out_n / 2, out_n / 2);
            let corner_val = sample_out(out_n - 1, out_n - 1);
            let quarter_val = sample_out(out_n / 4, out_n / 4);
            assert!(
                center_val > 0.24,
                "sim_n={sim_n}->256 center impulse missed center: center={center_val}"
            );
            assert_eq!(
                corner_val, 0.0,
                "sim_n={sim_n}->256 corner must remain zero"
            );
            assert_eq!(
                quarter_val, 0.0,
                "sim_n={sim_n}->256 quarter must not receive center impulse"
            );
        }
    }

    #[test]
    fn p1_9_and_p2_2_p2_3_plunge_vertical_gate_and_swept_hull_orientation() {
        // P1-9: waterfall plunge 12m above lower terrace pond must NOT excite lower pond.
        let plunge = ExtractedWakeSource {
            entity: Entity::from_bits(1),
            prev_abs_pos: [0.0, 12.0, 0.0],
            abs_pos: [0.0, 12.0, 0.0],
            forward_xz: Vec2::Y,
            velocity: Vec3::new(0.0, -10.0, 0.0),
            half_length: 1.0,
            half_beam: 1.0,
            draft: 1.0,
            bow_power: 2.0,
            stern_power: 2.0,
            transom_ratio: 0.5,
            wake_strength: 1.5,
            propeller_wash: 0.0,
            kind: 2,
            radius: 1.0,
            render_layers: nara_render_data::RenderLayers::DEFAULT,
        };
        assert!(
            pack_vessel_for_domain(&plunge, plunge.prev_abs_pos, [-16.0, -16.0], 0.0, 32.0)
                .is_none(),
            "upper-terrace plunge at y=12 must not couple into pond at y=0"
        );
        assert!(
            pack_vessel_for_domain(&plunge, plunge.prev_abs_pos, [-16.0, -16.0], 11.8, 32.0)
                .is_some(),
            "plunge at y=12 must couple into pond at y=11.8"
        );

        // P2-2 & P2-3: reversing/drifting hull keeps true bow orientation, normalizes velocity
        // before clamping, and stays culled-in when previous endpoint is inside domain.
        let hull_src = ExtractedWakeSource {
            entity: Entity::from_bits(2),
            prev_abs_pos: [0.0, 0.0, 0.0],
            abs_pos: [24.0, 0.0, 0.0], // outside 32m domain [-16..16], but prev is inside!
            forward_xz: Vec2::Y,       // bow points +Z while moving sideways at 80 m/s +X
            velocity: Vec3::new(80.0, 0.0, 0.0),
            half_length: 3.0,
            half_beam: 1.2,
            draft: 0.8,
            bow_power: 2.0,
            stern_power: 2.0,
            transom_ratio: 0.5,
            wake_strength: 1.0,
            propeller_wash: 0.5,
            kind: 0,
            radius: 1.2,
            render_layers: nara_render_data::RenderLayers::DEFAULT,
        };
        let packed =
            pack_vessel_for_domain(&hull_src, hull_src.prev_abs_pos, [-16.0, -16.0], 0.0, 32.0)
                .expect("swept hull whose prev_pos is inside domain must not be culled");
        // True bow axis stays (0, 1) rather than being overwritten by velocity (+1, 0).
        assert!((packed.forward_length[0]).abs() < 1e-5);
        assert!((packed.forward_length[1] - 1.0).abs() < 1e-5);
        // Velocity normalized then clamped to 40 m/s along +X.
        assert!((packed.curr_pos_speed[2] - 40.0).abs() < 1e-4);
        assert!((packed.vel_xz_pad[0] - 40.0).abs() < 1e-4);
        assert!(packed.vel_xz_pad[1].abs() < 1e-5);
    }

    #[test]
    fn wake_domain_key_shares_entity_anchored_wakes_and_isolates_targets_busy() {
        let mut world = nara_ecs::World::new();
        let cam = world.spawn_empty().id();
        let mk_target = || -> TargetKey {
            let p = crate::gpu::test_frame(
                &world,
                [(
                    cam,
                    nara_core::ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
                )],
            );
            (p.target().logical_id(), p.presentation_stamp())
        };
        let t1 = mk_target();
        let t2 = mk_target();
        assert_ne!(t1, t2);

        let e = Entity::from_bits(42);
        let v1 = RenderViewId::try_acquire().unwrap();
        let v2 = RenderViewId::try_acquire().unwrap();
        assert_eq!(
            WakeDomainKey::for_surface(WaterWakeAnchor3d::Entity, v1, e),
            WakeDomainKey::for_surface(WaterWakeAnchor3d::Entity, v2, e),
            "entity-anchored wakes must share one WakeDomainKey::Entity across views"
        );
        assert_ne!(
            WakeDomainKey::for_surface(WaterWakeAnchor3d::Camera, v1, e),
            WakeDomainKey::for_surface(WaterWakeAnchor3d::Camera, v2, e),
            "camera-anchored wakes stay per-view"
        );

        let mut life = WakeDomainLifecycle::new(5);
        // Target 1 steps & clears, then fails with TargetsBusy -> finish_target(t1, false).
        let (run1, _, _, clear1, origin1) = life.plan_step([10, 20], 128, false);
        assert!(run1 && clear1 && origin1 == [10, 20]);
        life.mark_stepped(t1, origin1, true);
        let (run_same, _, _, clear_same, origin_same) = life.plan_step([10, 20], 128, false);
        assert!(!run_same && !clear_same && origin_same == [10, 20]);

        life.finish_target(t1, false, 6);
        assert!(!life.initialized);
        assert_eq!(life.origin_texel, [0, 0]);
        assert!(!life.is_stepped());

        // Surviving sibling Target 2 re-records wake_clear_strips & wake_swe and commits!
        let (run2, _, _, clear2, origin2) = life.plan_step([10, 20], 128, false);
        assert!(run2 && clear2 && origin2 == [10, 20]);
        life.mark_stepped(t2, origin2, true);
        // Real Renderer order: finish_frame_extraction(true) clears stepped, then finish_target(t2, true).
        life.clear_stepped();
        assert!(!life.is_stepped());
        assert_eq!(life.effective_last_use(6), 6);
        life.finish_target(t2, true, 6);
        assert!(life.initialized);
        assert_eq!(life.origin_texel, [10, 20]);
        assert_eq!(life.last_use, 6);

        // Whole-frame abort discards staged entries without committing.
        let (run_abort, _, _, _, origin_abort) = life.plan_step([30, 40], 128, false);
        assert!(run_abort);
        life.mark_stepped(t1, origin_abort, true);
        life.discard_unsubmitted();
        assert_eq!(life.origin_texel, [10, 20]);
        assert!(!life.is_stepped());

        // Paused/empty/readout-only vessel upload guard.
        assert!(!should_upload_wake_vessels(true, 0, 4));
        assert!(!should_upload_wake_vessels(false, 2, 4));
        assert!(!should_upload_wake_vessels(true, 2, 0));
        assert!(should_upload_wake_vessels(true, 2, 4));
    }

    #[test]
    fn zero_dt_view_does_not_freeze_later_live_view_and_entity_anchor_isolates_view_visibility() {
        let mut world = nara_ecs::World::new();
        let cam = world.spawn_empty().id();
        let packet = crate::gpu::test_frame(
            &world,
            [(
                cam,
                nara_core::ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
            )],
        );
        let t1: TargetKey = (packet.target().logical_id(), packet.presentation_stamp());

        let mut life = WakeDomainLifecycle::new(1);
        // View 0 is a 0-dt reflection/probe view (substeps == 0): it clears the fresh domain
        // without setting stepped=true so View 1 can still advance the simulation.
        let (run0, _, _, clear0, origin0) = life.plan_step([4, 8], 128, false);
        assert!(run0 && clear0);
        life.mark_stepped(t1, origin0, false); // substeps == 0
        assert!(!life.is_stepped());
        assert!(life.effective_initialized());

        // View 1 is the live gameplay view (substeps > 0): it MUST still run simulation,
        // and MUST NOT redundantly re-clear what View 0 already cleared.
        let (run1, dx1, dz1, clear1, origin1) = life.plan_step([4, 8], 128, false);
        assert!(run1 && !clear1 && dx1 == 0 && dz1 == 0 && origin1 == [4, 8]);
        life.mark_stepped(t1, origin1, true); // substeps > 0
        assert!(life.is_stepped());

        // View 2 in the same frame skips double-stepping.
        let (run2, _, _, clear2, _) = life.plan_step([4, 8], 128, false);
        assert!(!run2 && !clear2);

        // Layer / ViewVisibility isolation:
        // Probe view only sees layer 2, while boat and water live on layer 1 (DEFAULT).
        let layer1 = RenderLayers::layer(0);
        let layer2 = RenderLayers::layer(1);
        let mut probe_view = packet.views()[0];
        probe_view.view_layers = nara_render_core::RenderLayerMask::from_bits(layer2.bits());
        let probe_vis = ViewVisibility::capture(&world, &probe_view);
        let boat = world.spawn_empty().id();
        assert!(!probe_vis.sees(boat, layer1));
        assert!(
            wake_vessel_accepted(WaterWakeAnchor3d::Entity, &probe_vis, layer1, boat, layer1),
            "Entity-anchored wake must accept world-physical vessels intersecting surface_layers even when probe view hides them"
        );
        assert!(
            !wake_vessel_accepted(WaterWakeAnchor3d::Entity, &probe_vis, layer1, boat, layer2),
            "Entity-anchored wake must still reject vessels on disjoint render_layers"
        );
        assert!(
            !wake_vessel_accepted(WaterWakeAnchor3d::Camera, &probe_vis, layer1, boat, layer1),
            "Camera-anchored per-view wake continues to honor ViewVisibility"
        );
    }

    #[test]
    fn select_domain_vessels_sorts_deterministically_by_distance_and_entity() {
        let mk = |bits: u64, x: f64, z: f64| ExtractedWakeSource {
            entity: Entity::from_bits(bits),
            prev_abs_pos: [x, 0.0, z],
            abs_pos: [x, 0.0, z],
            forward_xz: Vec2::Y,
            velocity: Vec3::new(0.0, 0.0, 5.0),
            half_length: 2.0,
            half_beam: 1.0,
            draft: 0.8,
            bow_power: 2.0,
            stern_power: 2.0,
            transom_ratio: 0.5,
            wake_strength: bits as f32, // tag vessel by entity bits in wake_strength
            propeller_wash: 0.0,
            kind: 0,
            radius: 1.0,
            render_layers: nara_render_data::RenderLayers::DEFAULT,
        };
        // Unsorted order: far entity 1, equal-distance entities 9 and 3, nearest entity 7.
        let sources = [
            mk(1, 20.0, 0.0),
            mk(9, 5.0, 0.0),
            mk(3, -5.0, 0.0),
            mk(7, 1.0, 0.0),
            mk(5, 12.0, 0.0),
        ];
        let mut scratch = Vec::new();
        let mut out = Vec::new();
        select_domain_vessels(
            &sources,
            [0.0, 0.0],
            [-32.0, -32.0],
            0.0,
            64.0,
            3,
            |_| true,
            &mut scratch,
            &mut out,
        );
        assert_eq!(out.len(), 3);
        // Nearest is entity 7 (d=1), then equal-distance tie d=5 broken by entity 3 before 9.
        let selected_tags: Vec<u32> = out.iter().map(|v| v.prev_pos_radius[3] as u32).collect();
        assert_eq!(selected_tags, vec![7, 3, 9]);
    }
}
