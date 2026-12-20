//! Headless particle counts and draw memory estimates. No renderer or readback required.

use std::time::Duration;

use nara_scene::spatial::GlobalTransform2d;

use super::{
    ParallaxAnchor2d, ParticleEmitterConfig, ParticleEmitterError, ParticleEmitterState2d,
};
use crate::GpuParticleEmitter2d;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Particle2dTier {
    FullGpuCompute,
    CpuFallback,
}

/// WebGPU limits relevant to the advance, plan, compact and indirect draw passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Particle2dLimits {
    pub compute_shaders: bool,
    pub indirect_draw: bool,
    pub max_storage_buffers_per_shader_stage: u32,
    pub max_storage_buffer_binding_size: u64,
    /// Minimum of max invocations per workgroup and max workgroup size X.
    pub max_workgroup_size: u32,
    pub max_workgroups_per_dimension: u32,
}

impl Default for Particle2dLimits {
    fn default() -> Self {
        Self {
            compute_shaders: true,
            indirect_draw: true,
            max_storage_buffers_per_shader_stage: 8,
            max_storage_buffer_binding_size: 128 << 20,
            max_workgroup_size: 256,
            max_workgroups_per_dimension: 65_535,
        }
    }
}

#[cfg(feature = "wgpu")]
impl From<&nara_render_core::gpu::GpuContext> for Particle2dLimits {
    fn from(gpu: &nara_render_core::gpu::GpuContext) -> Self {
        let limits = gpu.device().limits();
        let flags = gpu.adapter().get_downlevel_capabilities().flags;
        Self {
            compute_shaders: gpu.capabilities().compute_shaders
                && limits.max_compute_workgroup_storage_size >= 64 * 4,
            indirect_draw: flags.contains(wgpu::DownlevelFlags::INDIRECT_EXECUTION),
            max_storage_buffers_per_shader_stage: if flags
                .contains(wgpu::DownlevelFlags::VERTEX_STORAGE)
            {
                limits.max_storage_buffers_per_shader_stage
            } else {
                0
            },
            max_storage_buffer_binding_size: limits
                .max_storage_buffer_binding_size
                .min(limits.max_buffer_size),
            max_workgroup_size: limits
                .max_compute_workgroup_size_x
                .min(limits.max_compute_invocations_per_workgroup),
            max_workgroups_per_dimension: limits.max_compute_workgroups_per_dimension,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Particle2dPreviewBudgetReport {
    pub tier: Particle2dTier,
    /// Projected counts after applying the tier to the GPU pool.
    pub active_cpu: u32,
    pub active_gpu: u32,
    pub cpu_capacity: u32,
    pub gpu_capacity: u32,
    /// Both paths generate quad corners from vertex indices.
    pub estimated_vertex_bytes: u64,
    /// Live CPU quad instances plus GPU state and alive indices for live particles.
    pub estimated_instance_bytes: u64,
    /// Allocated GPU state, alive indices, ranks, indirect arguments and simulation uniform.
    pub estimated_gpu_pool_bytes: u64,
}

/// One optional emitter of each kind. Recreate to replay from the original seeds.
pub struct Particle2dPreview<'a> {
    cpu: Option<&'a ParticleEmitterConfig>,
    state: ParticleEmitterState2d,
    gpu: Option<&'a GpuParticleEmitter2d>,
    ages: Vec<(f32, f32)>,
    remainder: f32,
    next_birth: u32,
    started: bool,
}

impl<'a> Particle2dPreview<'a> {
    pub fn new(
        cpu: Option<&'a ParticleEmitterConfig>,
        gpu: Option<&'a GpuParticleEmitter2d>,
    ) -> Result<Self, ParticleEmitterError> {
        let mut state = ParticleEmitterState2d::default();
        if let Some(config) = cpu {
            state.prepare(config)?;
        }
        Ok(Self {
            cpu,
            state,
            gpu,
            ages: Vec::new(),
            remainder: 0.0,
            next_birth: 0,
            started: false,
        })
    }

    /// Advance one running tick. Ages are updated before new particles are admitted.
    pub fn step(&mut self, delta: Duration) {
        if delta.is_zero() {
            return;
        }
        if let Some(cpu) = self.cpu {
            self.state.advance(
                cpu,
                delta,
                &GlobalTransform2d::IDENTITY,
                ParallaxAnchor2d::default,
            );
        }
        let Some(gpu) = self.gpu else { return };
        let dt = delta.as_secs_f32();
        self.ages.retain_mut(|(age, life)| {
            *age += dt;
            *age < *life
        });
        let capacity = gpu.capacity();
        let mut wanted = if self.started {
            0
        } else {
            gpu.initial_burst.min(capacity)
        };
        self.started = true;
        if !gpu.one_shot {
            // The compute planner carries fractional credit in f32.
            let emissions = sanitize(gpu.emission_rate) * dt + self.remainder;
            self.remainder = emissions.fract();
            wanted += (emissions as u32).min(capacity);
        }
        let [a, b] =
            [gpu.lifetime_min, gpu.lifetime_max].map(|life| sanitize(life).clamp(0.001, 3600.0));
        let (min, max) = (a.min(b), a.max(b));
        for _ in 0..wanted.min(capacity - self.ages.len() as u32) {
            let t = lifetime_fraction(gpu.seed, self.next_birth);
            self.next_birth = self.next_birth.wrapping_add(1);
            self.ages
                .push((0.0, (min * (1.0 - t) + max * t).clamp(min, max)));
        }
    }
}

fn sanitize(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0e6)
    } else {
        0.0
    }
}

// The fifth PCG sample in gpu_particles_2d::spawn follows shape, angle and speed.
fn lifetime_fraction(seed: u32, birth: u32) -> f32 {
    let mut state = seed ^ birth.wrapping_mul(277_803_737);
    for _ in 0..5 {
        state = state.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    }
    let word = ((state >> ((state >> 28) + 4)) ^ state).wrapping_mul(277_803_737);
    (((word >> 22) ^ word) >> 8) as f32 / 16_777_216.0
}

/// Predict a fallback for reduced devices without mutating the simulation or runtime backend.
pub fn evaluate_particle2d_budget(
    preview: &Particle2dPreview<'_>,
    limits: Particle2dLimits,
) -> Particle2dPreviewBudgetReport {
    let capacity = preview.gpu.map_or(0, GpuParticleEmitter2d::capacity);
    let groups = capacity.div_ceil(64);
    let compute = limits.compute_shaders
        && limits.indirect_draw
        && limits.max_storage_buffers_per_shader_stage >= 4
        && limits.max_storage_buffer_binding_size >= u64::from(capacity.max(1)) * 32
        && limits.max_workgroup_size >= 64
        && limits.max_workgroups_per_dimension >= groups;
    let mut active_cpu = preview.state.particle_count() as u32;
    let mut active_gpu = preview.ages.len() as u32;
    let mut cpu_capacity = preview.cpu.map_or(0, |cpu| cpu.max_particles);
    let mut gpu_capacity = capacity;
    let tier = if compute {
        Particle2dTier::FullGpuCompute
    } else {
        active_cpu += active_gpu;
        active_gpu = 0;
        cpu_capacity += gpu_capacity;
        gpu_capacity = 0;
        Particle2dTier::CpuFallback
    };
    let estimated_gpu_pool_bytes = if gpu_capacity == 0 {
        0
    } else {
        u64::from(gpu_capacity) * (32 + 4 + 4) + u64::from(groups) * 4 + 32 + 128
    };
    Particle2dPreviewBudgetReport {
        tier,
        active_cpu,
        active_gpu,
        cpu_capacity,
        gpu_capacity,
        estimated_vertex_bytes: 0,
        estimated_instance_bytes: u64::from(active_cpu) * size_of::<[f32; 14]>() as u64
            + u64::from(active_gpu) * (32 + 4),
        estimated_gpu_pool_bytes,
    }
}
