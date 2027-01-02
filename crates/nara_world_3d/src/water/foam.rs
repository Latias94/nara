use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_core::{Affine3A, Mat3, Vec2, Vec3};
use nara_ecs::{ChildOf, Entity, World, bevy_ecs::entity::EntityHashSet};
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::{RenderPresentationStamp, RenderTarget, RenderViewId};
use nara_render_data_3d::world3d::horizontal;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{is_origin_exempt, local_affine},
};

use crate::{
    gpu::{Surface, compute_pipeline, sampler_layout, shader_module, texture_layout},
    interactors::GpuWorldInteractor3d,
    shader::builtin::FFT_OCEAN_3D,
};

use super::{
    Water3d,
    gpu::{ARRAY_VIEW, FILTERED, array_storage_layout, dynamic_buffer_layout, wake_layout},
};

pub(super) const FOAM_LABEL: &str = "nara.world3d.water.foam";
pub(super) const FOAM_SIZE: u32 = 256;
const FOAM_REACH: f32 = 128.0;
// `kelvin_wake` discards samples beyond sqrt(14500) metres from the hull.
pub(super) const WAKE_MARGIN: f32 = 121.0;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct FoamUniform {
    pub(super) relative_from_local: [[f32; 4]; 4],
    pub(super) up: [f32; 4],
    pub(super) region: [f32; 4],
    pub(super) previous_region: [f32; 4],
    pub(super) patch_inv: [f32; 4],
    pub(super) band_phase: [[f32; 4]; 3],
    pub(super) drift_time: [f32; 4],
    pub(super) layers: [u32; 4],
}

const _: () = {
    use std::mem::offset_of;

    assert!(size_of::<FoamUniform>() == 208);
    assert!(offset_of!(FoamUniform, relative_from_local) == 0);
    assert!(offset_of!(FoamUniform, up) == 64);
    assert!(offset_of!(FoamUniform, region) == 80);
    assert!(offset_of!(FoamUniform, previous_region) == 96);
    assert!(offset_of!(FoamUniform, patch_inv) == 112);
    assert!(offset_of!(FoamUniform, band_phase) == 128);
    assert!(offset_of!(FoamUniform, drift_time) == 176);
    assert!(offset_of!(FoamUniform, layers) == 192);
};

pub(super) struct FoamCompute {
    pub(super) layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
}

pub(super) fn admit(
    device: nara_render_core::gpu::PipelineDevice<'_>,
) -> Result<(), nara_render_core::gpu::WgpuRenderError> {
    nara_render_core::gpu::PipelineTarget::admit_compute(
        device,
        FOAM_LABEL,
        &[&layout_entries()],
        crate::shader::builtin::FFT_OCEAN_3D_UPDATE_FOAM_WORKGROUP_SIZE,
        0,
    )
}

pub(in crate::water) fn layout_entries() -> [wgpu::BindGroupLayoutEntry; 7] {
    let compute = wgpu::ShaderStages::COMPUTE;
    let image = |binding| texture_layout(binding, compute, FILTERED, ARRAY_VIEW);
    [
        dynamic_buffer_layout(
            5,
            compute,
            wgpu::BufferBindingType::Uniform,
            size_of::<FoamUniform>(),
        ),
        image(6),
        array_storage_layout(7),
        image(8),
        image(9),
        sampler_layout(10, compute, wgpu::SamplerBindingType::Filtering),
        wake_layout(11, compute),
    ]
}

#[cfg(test)]
#[test]
fn webgpu_core_foam_layout() {
    nara_render_core::gpu::adapter_matrix::check(
        nara_render_core::gpu::PipelineTarget::Compute,
        &[&layout_entries()],
        (1, 1),
        "Restricted-1",
    );
    nara_render_3d::assert_webgpu_core_layout(FOAM_LABEL, &[&layout_entries()]);
}

impl FoamCompute {
    pub(super) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(FOAM_LABEL),
            entries: &layout_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(FOAM_LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = shader_module(device, FOAM_LABEL, FFT_OCEAN_3D());
        Self {
            layout,
            pipeline: compute_pipeline(
                device,
                cache,
                &shader,
                Some(&pipeline_layout),
                "update_foam",
            ),
        }
    }

    pub(super) fn update(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        jobs: &[(wgpu::BindGroup, [u32; 2], u32)],
    ) {
        if jobs.is_empty() {
            return;
        }
        gpu.record_scope("world.water.foam", |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(FOAM_LABEL),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);

            use crate::shader::builtin::{FFT_OCEAN_3D_UPDATE_FOAM_WORKGROUP_SIZE, dispatch};
            for &(ref bindings, ref offsets, resolution) in jobs {
                let [x, y, z] = dispatch::dispatch_workgroups_2d(
                    [resolution; 2],
                    FFT_OCEAN_3D_UPDATE_FOAM_WORKGROUP_SIZE,
                );
                pass.set_bind_group(0, bindings, offsets);
                pass.dispatch_workgroups(x, y, z);
            }
        });
    }
}

#[derive(Clone, Copy)]
pub(super) struct FoamPose {
    // Carry the extraction snapshot through the first draw, before a WaterGpu exists.
    pub(super) ocean_budget_bytes: u64,
    pub(super) preset: nara_render_core::gpu::RenderBudgetPreset,
    axes: Mat3,
    root: Vec3,
    from_root: [f64; 3],
    origin: Option<WorldOriginOffset3d>,
}

impl FoamPose {
    pub(super) fn matches(self, next: Self) -> bool {
        if self.axes != next.axes || self.origin.is_some() != next.origin.is_some() {
            return false;
        }
        let origins = self.origin.zip(next.origin);
        let same_center = (0..3).all(|axis| {
            let root_motion = f64::from(next.root[axis]) - f64::from(self.root[axis]);
            let origin_motion = origins.map_or(0.0, |(previous, current)| {
                current.accumulated_offset[axis] - previous.accumulated_offset[axis]
            });
            root_motion + origin_motion == self.from_root[axis] - next.from_root[axis]
        });
        // For a single observed rebase, also recognize the exact f32 subtraction used by
        // the barrier. A distant root can round even before its descendants are propagated.
        same_center
            || origins.is_some_and(|(previous, current)| {
                current.generation == previous.generation.wrapping_add(1)
                    && current.accumulated_offset == previous.local_to_world_f64(current.last_delta)
                    && next.root == self.root - current.last_delta
                    && next.from_root == self.from_root
            })
    }
}

#[derive(Default)]
pub(super) struct FoamPosePath {
    locals: Vec<Affine3A>,
    visited: EntityHashSet,
}

impl FoamPosePath {
    pub(super) fn capture(
        &mut self,
        world: &World,
        surface: &Surface<Water3d>,
        origin: WorldOriginOffset3d,
    ) -> FoamPose {
        let budget = nara_render_core::gpu::RenderMemoryPressure::budget(world);
        let mut pose = FoamPose {
            ocean_budget_bytes: budget.resolved_ocean_budget_bytes(),
            preset: budget.preset,
            axes: Mat3::from(surface.world_from_local.matrix3),
            root: surface.world_from_local.translation.into(),
            from_root: [0.0; 3],
            origin: (!is_origin_exempt(world, surface.entity)).then_some(origin),
        };
        self.locals.clear();
        self.visited.clear();
        let mut cursor = Some(surface.entity);
        while let Some(entity) = cursor {
            if !self.visited.insert(entity) {
                return pose;
            }
            if let Some(local) = local_affine(world, entity) {
                self.locals.push(local);
            }
            cursor = world.get::<ChildOf>(entity).map(ChildOf::parent);
        }
        if let Some(root) = self.locals.pop() {
            let mut global = root;
            let mut from_root = Vec3::ZERO.as_dvec3();
            for &local in self.locals.iter().rev() {
                from_root += Mat3::from(global.matrix3).as_dmat3()
                    * Vec3::from(local.translation).as_dvec3();
                global *= local;
            }
            // Matches propagated poses including hierarchy shear. Explicit globals in
            // offscreen worlds still use their supplied transform.
            if global == surface.world_from_local {
                pose.root = root.translation.into();
                pose.from_root = from_root.to_array();
            }
        }
        pose
    }
}

pub(super) fn foam_region(water: Water3d, eye: [f64; 2]) -> [f64; 4] {
    let extent = if water.infinite_ocean {
        Vec2::splat(FOAM_REACH)
    } else {
        water.size.clamp(Vec2::splat(0.01), Vec2::splat(FOAM_REACH))
    };
    let limit = if water.infinite_ocean {
        [f64::INFINITY; 2]
    } else {
        ((water.size - extent) * 0.5)
            .max(Vec2::ZERO)
            .as_dvec2()
            .to_array()
    };
    let [x, z] = std::array::from_fn(|i| {
        let width = f64::from(extent[i]);
        let step = width / f64::from(FOAM_SIZE);
        let center = eye[i].clamp(-limit[i], limit[i]);
        (center / step).floor() * step - width * 0.5
    });
    [
        x,
        z,
        f64::from(extent.x).recip(),
        f64::from(extent.y).recip(),
    ]
}

pub(super) fn relative_region([x, z, inv_x, inv_z]: [f64; 4], anchor: [f64; 2]) -> [f32; 4] {
    [
        (x - anchor[0]) as f32,
        (z - anchor[1]) as f32,
        inv_x as f32,
        inv_z as f32,
    ]
}

pub(super) fn wake_affects_surface(
    row: &GpuWorldInteractor3d,
    surface: &Surface<Water3d>,
    up: Vec3,
) -> bool {
    if row.params[1] <= 0.0 {
        return false;
    }
    let center = Vec3::from_slice(&row.position_radius);
    let axis = Vec3::from_slice(&row.axis_half_height);
    let half_height = row.axis_half_height[3].clamp(0.0, 24.0);
    let radius = row.position_radius[3].clamp(0.2, 20.0);
    let falloff = row.params[0].clamp(0.0, 12.0);
    let velocity =
        Vec3::from_slice(&row.velocity_strength).clamp(Vec3::splat(-100.0), Vec3::splat(100.0));
    let tangent = velocity - up * up.dot(velocity);
    let speed = tangent.length();
    let immersion = radius + falloff + half_height * axis.dot(up).abs();
    let offset = center - surface.world_from_local.transform_point3(Vec3::ZERO);
    if speed <= 0.2 || offset.dot(up).abs() >= immersion {
        return false;
    }
    if surface.component.infinite_ocean {
        return true;
    }

    let direction = tangent / speed;
    let side = up.cross(direction);
    let stern = half_height * axis.dot(direction).abs();
    let beam = radius + half_height * axis.dot(side).abs();
    let reach = (speed * 4.0 + 5.0 * radius + falloff).clamp(4.0, 100.0);
    let local = surface.local_from_world;
    let [x, _, z] = surface.local_eye(center);
    let start = Vec2::new(x as f32, z as f32);
    let end = start - horizontal(local.transform_vector3(direction * (stern + reach)));
    // Bound the wake arms and stern wash in the water's local rectangle, including wakes
    // that enter a finite patch from beyond its clipped edge.
    let width = horizontal(local.transform_vector3(side)).abs() * (beam + 1.0 + 0.5 * reach);
    let bounds = surface.component.size * 0.5 + width;
    start.min(end).cmple(bounds).all() && start.max(end).cmpge(-bounds).all()
}

pub(super) const CAP_DECAY_MULT: f32 = 3.36;
pub(super) const AIR_DECAY_MULT: f32 = 0.49;
// Emit decay to the RGBA16F history only once rate * dt >= 0.004 (> 8x FP16 half-ULP at 1.0)
// so slow decay rates (e.g. 0.04 at 60 FPS) never stall on binary16 rounding.
pub(super) const MIN_FP16_DECAY_STEP: f32 = 0.004;

type TargetKey = (RenderTarget, RenderPresentationStamp);

#[derive(Clone, Copy, Default, Debug)]
pub(super) struct FoamChannelHistory {
    pub(super) cap_decay_accum: f32,
    pub(super) air_decay_accum: f32,
    pub(super) had_fft_crests: bool,
}

impl FoamChannelHistory {
    pub(super) fn advance_decay(self, decay_rate: f32, delta: f32) -> (f32, f32, f32, f32) {
        let cap_accum = self.cap_decay_accum + CAP_DECAY_MULT * decay_rate * delta;
        let (cap_step, next_cap) = if cap_accum >= MIN_FP16_DECAY_STEP {
            (cap_accum, 0.0)
        } else {
            (0.0, cap_accum)
        };
        let air_accum = self.air_decay_accum + AIR_DECAY_MULT * decay_rate * delta;
        let (air_step, next_air) = if air_accum >= MIN_FP16_DECAY_STEP {
            (air_accum, 0.0)
        } else {
            (0.0, air_accum)
        };
        (cap_step, air_step, next_cap, next_air)
    }
}

#[derive(Default)]
pub(super) struct FoamHistoryTracker {
    committed: HashMap<(RenderViewId, Entity), FoamChannelHistory>,
    staged: Vec<(TargetKey, (RenderViewId, Entity), FoamChannelHistory)>,
}

impl FoamHistoryTracker {
    pub(super) fn current(&self, key: (RenderViewId, Entity)) -> FoamChannelHistory {
        self.committed.get(&key).copied().unwrap_or_default()
    }

    pub(super) fn stage(
        &mut self,
        target: TargetKey,
        key: (RenderViewId, Entity),
        state: FoamChannelHistory,
    ) {
        self.staged.push((target, key, state));
    }

    pub(super) fn finish_target(&mut self, target: TargetKey, submitted: bool) {
        self.staged.retain(|&(owner, key, state)| {
            if owner != target {
                return true;
            }
            if submitted {
                self.committed.insert(key, state);
            }
            false
        });
    }

    pub(super) fn discard_unsubmitted(&mut self) {
        self.staged.clear();
    }
}

// With no source the shader multiplies the slow submerged_air channel by
// exp(-0.49 * decay * dt). Even saturated foam falls below half a binary16
// subnormal after 18 e-folds.
pub(super) fn wake_lifetime(foam: &FoamUniform, previous: f32) -> f32 {
    if foam.layers[3] != 0 {
        18.0
    } else {
        (previous - AIR_DECAY_MULT * foam.patch_inv[3] * foam.drift_time[2]).max(0.0)
    }
}

#[test]
fn wake_lifetime_preserves_paused_trails_and_expires_after_decay() {
    let mut foam = FoamUniform::zeroed();
    assert_eq!(wake_lifetime(&foam, 0.0), 0.0);
    foam.layers[3] = 1;
    let initial = wake_lifetime(&foam, 0.0);
    foam.layers[3] = 0;
    foam.patch_inv[3] = 2.0;
    assert_eq!(wake_lifetime(&foam, initial), initial);
    foam.drift_time[2] = 12.0;
    let fading = wake_lifetime(&foam, initial);
    assert!(fading > 0.0 && fading < initial);
    assert_eq!(wake_lifetime(&foam, fading), 0.0);
}

#[test]
fn slow_submerged_air_decay_tracks_analytic_curve_in_fp16() {
    fn quantize_fp16(value: f32) -> f32 {
        // Exact IEEE-754 binary16 round-to-nearest-even for values in [0, 2).
        if value <= 0.0 {
            return 0.0;
        }
        let bits = value.to_bits();
        let exp = ((bits >> 23) & 0xff) as i32 - 127;
        if exp < -24 {
            return 0.0;
        }
        let ulp = if exp < -14 {
            2.0_f32.powi(-24)
        } else {
            2.0_f32.powi(exp - 10)
        };
        (value / ulp).round_ties_even() * ulp
    }

    let decay_rate = 0.04_f32;
    let dt = 1.0_f32 / 60.0;
    let frames = 600;
    let initial = 0.625_f32;
    let mut state = FoamChannelHistory::default();
    let mut air = initial;
    for _ in 0..frames {
        let (_, air_step, next_cap, next_air) = state.advance_decay(decay_rate, dt);
        state.cap_decay_accum = next_cap;
        state.air_decay_accum = next_air;
        air = quantize_fp16(air * (-air_step).exp());
    }
    let analytic = initial * (-AIR_DECAY_MULT * decay_rate * (frames as f32 * dt)).exp();
    assert!(
        air < initial - 0.08 && (air - analytic).abs() < 0.01,
        "FP16 slow decay stalled or drifted: air={air} analytic={analytic}"
    );
}
