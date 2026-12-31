use std::sync::{Arc, OnceLock};

use bytemuck::{Pod, Zeroable};
use nara_core::{Affine2, Vec2};
use nara_render_core::ComputeEntryReflection;
use nara_render_core::gpu::{
    ComputeBindGroup, ComputeBinding, ComputeBuffer, ComputePassSpec, ComputePipelineSpec,
    ComputeShader, GpuComputeGraph, GpuContext, WgpuRenderError,
};
use nara_render_data::{GpuParticleEmitter2d, GpuParticleSpawnShape2d};

use crate::shader::builtin::{
    GPU_PARTICLES_2D, GPU_PARTICLES_2D_CS_ADVANCE_REFLECTION,
    GPU_PARTICLES_2D_CS_ADVANCE_WORKGROUP_SIZE, GPU_PARTICLES_2D_CS_COMPACT_REFLECTION,
    GPU_PARTICLES_2D_CS_COMPACT_WORKGROUP_SIZE, GPU_PARTICLES_2D_CS_PLAN_REFLECTION,
    GPU_PARTICLES_2D_CS_PLAN_WORKGROUP_SIZE, dispatch::dispatch_workgroups_1d,
};

const _: () = {
    // Advance and compact use the same per-workgroup rank table. Plan runs once.
    let [x, y, z] = GPU_PARTICLES_2D_CS_ADVANCE_WORKGROUP_SIZE;
    let [cx, cy, cz] = GPU_PARTICLES_2D_CS_COMPACT_WORKGROUP_SIZE;
    assert!(x == cx && y == 1 && cy == 1 && z == 1 && cz == 1);
    let [x, y, z] = GPU_PARTICLES_2D_CS_PLAN_WORKGROUP_SIZE;
    assert!(x == 1 && y == 1 && z == 1);
};

pub(super) const PARTICLE_BYTES: u64 = 32;
pub(super) const LABEL: &str = "nara_gpu_particles_2d";

/// Evaluate immutable shader limits once per device epoch, before scheduling any GPU jobs.
pub(in crate::gpu::sprite_tile) struct ParticleLimits {
    storage: u64,
    dispatch: u32,
}

impl ParticleLimits {
    pub(in crate::gpu::sprite_tile) fn admit(
        compute: bool,
        flags: wgpu::DownlevelFlags,
        features: wgpu::Features,
        limits: &wgpu::Limits,
    ) -> Result<Self, WgpuRenderError> {
        use super::super::{Projection, textures::sprite_entries};
        use nara_render_core::ComputeBindingKind as Kind;
        use nara_render_core::gpu::{LayoutEntries as L, device_capability_limits};
        crate::gpu::admission::inter_stage(limits)?;
        let mut caps = device_capability_limits(limits, flags, features);
        caps.compute &= compute;
        let check = |req: nara_render_core::gpu::PipelineRequirements| {
            req.check(&caps)
                .map_err(|violation| WgpuRenderError::PipelineRequirements {
                    label: LABEL,
                    violation,
                })
        };
        if !flags.contains(wgpu::DownlevelFlags::INDIRECT_EXECUTION) {
            return Err(WgpuRenderError::Device(
                "2D particles require indirect execution".into(),
            ));
        }
        let uniform =
            size_of::<SimulationParams>().max(size_of::<super::ParticleViewUniform>()) as u64;
        if uniform
            > limits
                .max_uniform_buffer_binding_size
                .min(limits.max_buffer_size)
        {
            return Err(WgpuRenderError::Capacity("2D particle uniforms"));
        }
        let groups = [
            &sprite_entries()[..],
            &super::draw_entries(),
            &Projection::Particles.view_entries(false),
        ];
        // The selected color and stencil formats are checked by the draw pipeline.
        check(crate::gpu::admission::raster(&[], None, 1).requirements(&groups))?;
        let mut entries = Vec::new();
        for entry in [
            GPU_PARTICLES_2D_CS_ADVANCE_REFLECTION,
            GPU_PARTICLES_2D_CS_PLAN_REFLECTION,
            GPU_PARTICLES_2D_CS_COMPACT_REFLECTION,
        ] {
            entries.clear();
            for binding in entry.bindings {
                let ty = match (binding.group, binding.kind) {
                    (0, Kind::UniformBuffer { .. }) => L::uniform::<()>(false),
                    (0, Kind::StorageBuffer { read_only, .. }) => {
                        L::storage::<()>(read_only, false)
                    }
                    _ => {
                        return Err(WgpuRenderError::Validation(
                            "unexpected particle resource".into(),
                        ));
                    }
                };
                entries.push(L(wgpu::ShaderStages::COMPUTE).at(binding.binding, ty));
            }
            check(crate::gpu::admission::compute(&entries, &entry))?;
        }
        Ok(Self {
            storage: limits
                .max_storage_buffer_binding_size
                .min(limits.max_buffer_size),
            dispatch: limits.max_compute_workgroups_per_dimension,
        })
    }

    pub(super) fn capacity(&self, capacity: u32) -> Result<(), WgpuRenderError> {
        if u64::from(capacity) * PARTICLE_BYTES > self.storage {
            return Err(WgpuRenderError::Capacity("2D particle storage buffers"));
        }
        if capacity.div_ceil(GPU_PARTICLES_2D_CS_ADVANCE_WORKGROUP_SIZE[0]) > self.dispatch {
            return Err(WgpuRenderError::Capacity("2D particle dispatch"));
        }
        Ok(())
    }
}

pub(super) async fn compile(gpu: GpuContext) -> Result<Arc<[ComputeShader; 3]>, WgpuRenderError> {
    let compile = async |reflection: &ComputeEntryReflection| {
        ComputePipelineSpec {
            label: LABEL,
            source: GPU_PARTICLES_2D(),
            entry_point: reflection.entry_point,
        }
        .compile_prereflected_async(&gpu, reflection)
        .await
    };
    Ok(Arc::new([
        compile(&GPU_PARTICLES_2D_CS_ADVANCE_REFLECTION).await?,
        compile(&GPU_PARTICLES_2D_CS_PLAN_REFLECTION).await?,
        compile(&GPU_PARTICLES_2D_CS_COMPACT_REFLECTION).await?,
    ]))
}

pub(super) struct EmitterGpu {
    particles: ComputeBuffer,
    alive: ComputeBuffer,
    pub(super) indirect: ComputeBuffer,
    pub(super) params: ComputeBuffer,
    pub(super) graph: GpuComputeGraph,
    draw_binding: OnceLock<wgpu::BindGroup>,
}

impl EmitterGpu {
    pub(super) async fn create(
        gpu: GpuContext,
        shaders: Arc<[ComputeShader; 3]>,
        capacity: u32,
    ) -> Result<Arc<Self>, WgpuRenderError> {
        use wgpu::BufferUsages as U;
        let slots = u64::from(capacity);
        let advance_groups =
            dispatch_workgroups_1d(capacity, GPU_PARTICLES_2D_CS_ADVANCE_WORKGROUP_SIZE);
        let buffer =
            async |label, bytes, usage| ComputeBuffer::new_async(&gpu, label, bytes, usage).await;
        let particles = buffer(
            "nara_gpu_particles_2d_state",
            slots * PARTICLE_BYTES,
            U::STORAGE | U::COPY_DST,
        )
        .await?;
        let alive = buffer("nara_gpu_particles_2d_alive", slots * 4, U::STORAGE).await?;
        let indirect = buffer(
            "nara_gpu_particles_2d_indirect",
            32,
            U::STORAGE | U::INDIRECT | U::COPY_DST,
        )
        .await?;
        let ranks = buffer(
            "nara_gpu_particles_2d_ranks",
            (slots + u64::from(advance_groups[0])) * 4,
            U::STORAGE,
        )
        .await?;
        let params = buffer(
            "nara_gpu_particles_2d_params",
            size_of::<SimulationParams>() as u64,
            U::UNIFORM | U::COPY_DST,
        )
        .await?;

        let storage = |binding, buffer| ComputeBinding::StorageBuffer {
            binding,
            buffer,
            read_only: false,
        };
        let uniform = ComputeBinding::UniformBuffer {
            binding: 0,
            buffer: &params,
        };
        let particle_binding = storage(1, &particles);
        let alive_binding = storage(2, &alive);
        let args = storage(3, &indirect);
        let ranks = storage(4, &ranks);
        let advance = [uniform, particle_binding, ranks];
        let plan = [uniform, args, ranks];
        let compact = [uniform, particle_binding, alive_binding, args, ranks];
        let passes: [(&str, &[_], [u32; 3]); 3] = [
            ("nara_gpu_particles_2d_advance", &advance, advance_groups),
            (
                "nara_gpu_particles_2d_plan",
                &plan,
                dispatch_workgroups_1d(1, GPU_PARTICLES_2D_CS_PLAN_WORKGROUP_SIZE),
            ),
            (
                "nara_gpu_particles_2d_compact",
                &compact,
                dispatch_workgroups_1d(capacity, GPU_PARTICLES_2D_CS_COMPACT_WORKGROUP_SIZE),
            ),
        ];
        let mut graph = GpuComputeGraph::new();
        for (pipeline, (label, bindings, workgroups)) in shaders.iter().zip(passes) {
            graph
                .add_pass_async(
                    &gpu,
                    ComputePassSpec {
                        label,
                        pipeline,
                        bind_groups: &[ComputeBindGroup { group: 0, bindings }],
                        workgroups,
                    },
                )
                .await?;
        }
        Ok(Arc::new(Self {
            particles,
            alive,
            indirect,
            params,
            graph,
            draw_binding: OnceLock::new(),
        }))
    }

    pub(super) fn record_reset(&self, encoder: &mut wgpu::CommandEncoder) {
        // Clear live particles, indirect draws and the emission clock in the same encoder.
        // Advance and compact overwrite the ranks and live indices before any draw uses them.
        encoder.clear_buffer(self.particles.buffer(), 0, None);
        encoder.clear_buffer(self.indirect.buffer(), 0, None);
    }

    pub(super) fn draw_binding(
        &self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
    ) -> wgpu::BindGroup {
        self.draw_binding
            .get_or_init(|| {
                nara_render_core::gpu::GpuContext::create_bind_group(
                    device,
                    &wgpu::BindGroupDescriptor {
                        label: Some(LABEL),
                        layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: self.particles.buffer().as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: self.alive.buffer().as_entire_binding(),
                            },
                        ],
                    },
                )
            })
            .clone()
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct SimulationParams {
    spawn_axes: [f32; 4],
    origin_shape: [f32; 4],
    speed_lifetime: [f32; 4],
    direction_forces: [f32; 4],
    gravity_drag_dt: [f32; 4],
    emission: [f32; 4],
    counts: [u32; 4],
    modes: [u32; 4],
}

impl SimulationParams {
    pub(super) fn origin_shift(shift: [f64; 2]) -> Self {
        let mut params = Self::zeroed();
        let coarse = shift.map(|axis| axis as f32);
        for (axis, coarse) in coarse.into_iter().enumerate() {
            params.origin_shape[axis] = coarse;
            params.emission[axis + 1] = (shift[axis] - f64::from(coarse)) as f32;
        }
        params.modes[3] = 1;
        params
    }

    pub(super) fn rebase_origin(&mut self, shift: [f64; 2]) {
        for (origin, shift) in self.origin_shape.iter_mut().zip(shift) {
            *origin = (f64::from(*origin) + shift) as f32;
        }
    }

    pub(super) fn suspend_births(&mut self) {
        self.modes[3] = 2;
    }

    pub(super) fn allows_births(&self) -> bool {
        self.modes[3] == 0
    }

    pub(super) fn new(
        value: &GpuParticleEmitter2d,
        transform: Affine2,
        dt: f32,
        burst: u32,
    ) -> Self {
        let transform = if value.local_space {
            Affine2::IDENTITY
        } else {
            transform
        };
        let (shape, extents) = match value.shape {
            GpuParticleSpawnShape2d::Point => (0, Vec2::ZERO),
            GpuParticleSpawnShape2d::Circle { radius, ring_only } => {
                (1 + u32::from(ring_only), Vec2::splat(nonnegative(radius)))
            }
            GpuParticleSpawnShape2d::Box { half_extents } => (3, sane_vec(half_extents).abs()),
            GpuParticleSpawnShape2d::Edge { half_length } => {
                (4, Vec2::new(nonnegative(half_length), 0.0))
            }
        };
        let speed = [nonnegative(value.speed_min), nonnegative(value.speed_max)];
        let life = [value.lifetime_min, value.lifetime_max]
            .map(|life| nonnegative(life).clamp(0.001, 3600.0));
        let direction = sane_vec(value.direction).normalize_or(Vec2::Y);
        let gravity = sane_vec(value.gravity);
        let capacity = value.capacity();
        Self {
            spawn_axes: transform.matrix2.to_cols_array(),
            origin_shape: [
                transform.translation.x,
                transform.translation.y,
                extents.x,
                extents.y,
            ],
            speed_lifetime: [
                speed[0].min(speed[1]),
                speed[0].max(speed[1]),
                life[0].min(life[1]),
                life[0].max(life[1]),
            ],
            direction_forces: [
                direction.y.atan2(direction.x),
                nonnegative(value.spread_radians).min(std::f32::consts::TAU),
                sane(value.radial_accel),
                sane(value.tangential_accel),
            ],
            gravity_drag_dt: [gravity.x, gravity.y, nonnegative(value.drag), dt],
            emission: [nonnegative(value.emission_rate), 0.0, 0.0, 0.0],
            counts: [
                capacity,
                dispatch_workgroups_1d(capacity, GPU_PARTICLES_2D_CS_ADVANCE_WORKGROUP_SIZE)[0],
                value.seed,
                value.initial_burst.min(capacity),
            ],
            modes: [shape, u32::from(value.one_shot), burst.min(capacity), 0],
        }
    }

    pub(super) fn dt(&self) -> f32 {
        self.gravity_drag_dt[3]
    }

    pub(super) fn bursts(&self) -> bool {
        self.allows_births() && self.counts[3] != 0
    }

    pub(super) fn immediate_burst(&self) -> u32 {
        if self.allows_births() {
            self.modes[2]
        } else {
            0
        }
    }

    pub(super) fn add_burst(&mut self, count: u32) {
        self.modes[2] = self.modes[2].saturating_add(count).min(self.counts[0]);
    }

    pub(super) fn emits_continuously(&self) -> bool {
        self.allows_births() && self.modes[1] == 0 && self.emission[0] > 0.0
    }

    pub(super) fn maximum_lifetime(&self) -> f32 {
        self.speed_lifetime[3]
    }
}

fn sane_vec(value: Vec2) -> Vec2 {
    Vec2::from_array(value.to_array().map(sane))
}

pub(super) fn nonnegative(value: f32) -> f32 {
    sane(value).max(0.0)
}

fn sane(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(-1.0e6, 1.0e6)
    } else {
        0.0
    }
}

#[cfg(all(test, feature = "shader-reflect"))]
#[test]
fn particle_reflections_match_dynamic_wgsl() {
    use nara_render_core::ComputeBindingKind;

    let limits = wgpu::Limits::default();
    for (entry_point, reflection, slots) in [
        (
            "cs_advance",
            GPU_PARTICLES_2D_CS_ADVANCE_REFLECTION,
            &[0, 1, 4][..],
        ),
        (
            "cs_plan",
            GPU_PARTICLES_2D_CS_PLAN_REFLECTION,
            &[0, 3, 4][..],
        ),
        (
            "cs_compact",
            GPU_PARTICLES_2D_CS_COMPACT_REFLECTION,
            &[0, 1, 2, 3, 4][..],
        ),
    ] {
        let spec = ComputePipelineSpec {
            label: LABEL,
            source: GPU_PARTICLES_2D(),
            entry_point,
        };
        let dynamic = spec.reflect(&limits).unwrap();
        assert_eq!(
            spec.validate_prereflected(&limits, &reflection).unwrap(),
            dynamic.workgroup_size
        );
        assert_eq!(
            reflection.workgroup_storage_bytes,
            dynamic.workgroup_storage_bytes
        );
        assert_eq!(dynamic.groups.len(), 1);
        assert_eq!(
            dynamic.groups[&0].keys().copied().collect::<Vec<_>>(),
            slots
        );
        assert_eq!(reflection.bindings.len(), slots.len());
        for binding in reflection.bindings {
            assert_eq!(
                dynamic.groups[&binding.group][&binding.binding], binding.kind,
                "{entry_point}"
            );
            // Check the host allocations independently of the shared Naga extractor.
            let expected = match binding.binding {
                0 => ComputeBindingKind::UniformBuffer {
                    min_size: size_of::<SimulationParams>() as u32,
                },
                slot => ComputeBindingKind::StorageBuffer {
                    read_only: false,
                    min_size: if matches!(slot, 1 | 3) { 32 } else { 4 },
                },
            };
            assert_eq!(binding.kind, expected, "{entry_point}");
        }
    }
}
