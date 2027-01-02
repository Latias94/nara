use super::*;
#[derive(Clone, Copy, Debug)]
pub(super) struct TrailRingSnapshot {
    pub(super) initialized: bool,
    pub(super) committed_cell: [i64; 2],
    pub(super) committed_extent: f32,
    pub(super) committed_elapsed: Option<Duration>,
    pub(super) committed_ref_y: f64,
    pub(super) committed_pending_decay_dt: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TrailStepDecision {
    pub(super) effective_reset: bool,
    pub(super) shift: [i32; 2],
    pub(super) decay: f32,
    pub(super) next_pending_decay_dt: f64,
    pub(super) next_ref_y: f64,
    pub(super) stamp_live: bool,
}

#[derive(Clone)]
pub(super) struct TrailSubmissionPlan {
    pub(super) camera: Entity,
    pub(super) target: RenderTarget,
    pub(super) stamp: Option<RenderPresentationStamp>,
    pub(super) curr_cell: [i64; 2],
    pub(super) origin_world_xz: [f64; 2],
    pub(super) extent_m: f32,
    pub(super) texel_size: f32,
    pub(super) elapsed: Duration,
    pub(super) effective_reset: bool,
    pub(super) shift: [i32; 2],
    pub(super) decay: f32,
    pub(super) next_pending_decay_dt: f64,
    pub(super) next_ref_y: f64,
    pub(super) recovery_seconds: f64,
    pub(super) interactors: std::ops::Range<usize>,
}

// A recorded attempt can be discarded independently of other targets in a submission.
pub(super) struct RingUsage {
    pub(super) camera: Entity,
    pub(super) staged_camera: Entity,
    pub(super) last_used_submission: u64,
}

impl RingUsage {
    pub(super) fn new(camera: Entity) -> Self {
        Self {
            camera,
            staged_camera: camera,
            last_used_submission: 0,
        }
    }

    pub(super) fn finish(&mut self, committed: Option<u64>) {
        if let Some(age) = committed {
            self.camera = self.staged_camera;
            self.last_used_submission = age;
        } else {
            self.staged_camera = self.camera;
        }
    }

    pub(super) fn retained(&self, committed: u64) -> bool {
        committed.saturating_sub(self.last_used_submission) <= RING_IDLE_SUBMISSIONS
    }
}

// Unseen history can use spare slots, but must not delay a newly visible field
// until the idle timeout. In-flight charges alone never evict live history.
pub(super) fn retire_idle_rings(
    limit: u64,
    ranked_bytes: u64,
    idle: impl Iterator<Item = (TrailRingKey, u64)>,
    pending: &mut HashSet<TrailRingKey>,
) {
    let spare =
        usize::try_from(limit.saturating_sub(ranked_bytes) / RING_BYTES).unwrap_or(usize::MAX);
    let mut idle: Vec<_> = idle.filter(|(key, _)| !pending.contains(key)).collect();
    if idle.len() > spare {
        idle.sort_unstable_by_key(|(key, age)| {
            (
                *age,
                key.view,
                key.field,
                key.terrain,
                key.origin_exempt,
                key.field_exempt,
            )
        });
        pending.extend(
            idle.iter()
                .take(idle.len().saturating_sub(spare))
                .map(|&(key, _)| key),
        );
    }
}

#[derive(Clone, Copy)]
pub(super) struct TrailRingState {
    pub(super) target: RenderTarget,
    pub(super) stamp: Option<RenderPresentationStamp>,
    pub(super) slot: usize,
    pub(super) cell: [i64; 2],
    pub(super) origin_world_xz: [f64; 2],
    pub(super) extent: f32,
    pub(super) elapsed: Option<Duration>,
    pub(super) ref_y: f64,
    pub(super) pending_decay_dt: f64,
    pub(super) remaining_active_seconds: f64,
    pub(super) recovery_seconds: f64,
    pub(super) submission: u64,
    pub(super) recorded_by_view: Option<RenderViewId>,
}
pub(super) struct TrailRing {
    pub(super) uniform_buffer: wgpu::Buffer,
    pub(super) interactor_buffer: wgpu::Buffer,
    pub(super) textures: [MeteredAllocation<wgpu::Texture>; 2],
    pub(super) views: [wgpu::TextureView; 2],
    pub(super) compute_groups: [wgpu::BindGroup; 2],
    pub(super) usage: RingUsage,
    pub(super) committed: TrailRingState,
    pub(super) staged: Option<TrailRingState>,
}
impl TrailRing {
    pub(super) fn new(
        target_gpu: &mut impl TrailEncodeTarget,
        budget: &GpuByteBudget,
        layout: &wgpu::BindGroupLayout,

        plan: &TrailSubmissionPlan,
    ) -> Result<Self, WgpuRenderError> {
        let camera = plan.camera;
        let target = plan.target;
        let epoch = target_gpu.gpu_context().epoch();
        let descriptor = wgpu::TextureDescriptor {
            label: Some("nara_foliage3d_trail"),
            size: wgpu::Extent3d {
                width: TRAIL_RESOLUTION,
                height: TRAIL_RESOLUTION,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        };
        let textures = [
            target_gpu
                .uploads()
                .create_texture(&descriptor, Some(budget))?,
            target_gpu
                .uploads()
                .create_texture(&descriptor, Some(budget))?,
        ];
        let views = [
            textures[0].get(epoch)?.create_view(&Default::default()),
            textures[1].get(epoch)?.create_view(&Default::default()),
        ];
        let uniform_buffer = target_gpu
            .uploads()
            .create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some("nara_foliage3d_trail_uniform"),
                    size: size_of::<TrailUniform>() as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?
            .get(epoch)?
            .clone();
        let interactor_buffer = target_gpu
            .uploads()
            .create_buffer(
                &wgpu::BufferDescriptor {
                    label: Some("nara_foliage3d_trail_interactors"),
                    size: (MAX_TRAIL_INTERACTORS * size_of::<TrailInteractor>()) as u64,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                },
                None,
            )?
            .get(epoch)?
            .clone();
        // Pre-create both ping-pong compute bind groups indexed by destination write slot.
        let compute_groups = [0usize, 1usize].map(|write_slot| {
            let read_slot = 1 - write_slot;
            nara_render_core::gpu::GpuContext::create_bind_group(
                target_gpu.device(),
                &wgpu::BindGroupDescriptor {
                    label: Some("nara_foliage3d_trail_compute"),
                    layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: uniform_buffer.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: interactor_buffer.as_entire_binding(),
                        },
                        texture_entry(2, &views[read_slot]),
                        texture_entry(3, &views[write_slot]),
                    ],
                },
            )
        });
        Ok(Self {
            textures,
            views,
            compute_groups,
            uniform_buffer,
            interactor_buffer,
            usage: RingUsage::new(camera),
            staged: None,
            committed: TrailRingState {
                target,
                stamp: None,
                slot: 0,
                cell: [0; 2],
                origin_world_xz: [0.; 2],
                extent: 48.,
                elapsed: None,
                ref_y: 0.,
                pending_decay_dt: 0.,
                remaining_active_seconds: 0.,
                recovery_seconds: 1.,
                submission: 0,
                recorded_by_view: None,
            },
        })
    }
    pub(super) fn recording(&self, submission: u64) -> Option<&TrailRingState> {
        self.staged.as_ref().filter(|s| s.submission == submission)
    }
    pub(super) fn snapshot(&self) -> TrailRingSnapshot {
        TrailRingSnapshot {
            initialized: self.committed.stamp.is_some(),
            committed_cell: self.committed.cell,
            committed_extent: self.committed.extent,
            committed_elapsed: self.committed.elapsed,
            committed_ref_y: self.committed.ref_y,
            committed_pending_decay_dt: self.committed.pending_decay_dt,
        }
    }
}
#[cfg(test)]
/// Exponential trail decay reaching 5% residual crush after recovery.
pub(super) fn trail_decay_factor(dt_seconds: f64, recovery_seconds: f64) -> f32 {
    if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
        return 1.0;
    }
    let recovery = if recovery_seconds.is_finite() {
        recovery_seconds.max(0.05)
    } else {
        4.5
    };
    (-TRAIL_RECOVERY_DECAY_K * dt_seconds / recovery).exp() as f32
}

/// Resolves the per-submission trail decay factor and remaining unapplied decay time.
///
/// Accumulates unapplied time until `1.0 - exp(-k * acc_dt / recovery)` reaches at least
/// `1 / 256` (safely above `Rgba16Float` ULP across `[0, 1]`), preventing rounding stagnation at
/// long `trail_recovery_seconds` (e.g. `3600s` at 60fps).
pub(super) fn resolve_trail_decay(
    prev_pending_dt: f64,
    dt_seconds: f64,
    recovery_seconds: f64,
) -> (f32, f64) {
    let pending = if prev_pending_dt.is_finite() && prev_pending_dt > 0.0 {
        prev_pending_dt
    } else {
        0.0
    };
    if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
        return (1.0, pending);
    }
    let recovery = if recovery_seconds.is_finite() {
        recovery_seconds.max(0.05)
    } else {
        4.5
    };
    let acc_dt = pending + dt_seconds;
    let factor = (-TRAIL_RECOVERY_DECAY_K * acc_dt / recovery).exp();
    if 1.0 - factor >= MIN_TRAIL_DECAY_DROP {
        (factor as f32, 0.0)
    } else {
        (1.0, acc_dt)
    }
}

// Rank the closest point of the transformed patch, including rotated height ranges.
pub(super) fn coverage_distance(
    field: super::super::ResolvedField<'_>,
    eye: [f64; 3],
    offset: [f64; 3],
) -> Option<f64> {
    let bounds = field.bounds()?;
    let extent =
        f64::from(finite(field.surface.component.settings.trail_extent_m, 48.).clamp(4., 512.));
    let radius = extent * (0.5 + 1. / f64::from(TRAIL_RESOLUTION));
    let distance = [0, 2].map(|i| {
        let p = eye[i] - offset[i];
        (p - p.clamp(f64::from(bounds.min()[i]), f64::from(bounds.max()[i]))).abs()
    });
    (distance[0] <= radius && distance[1] <= radius)
        .then_some(distance[0] * distance[0] + distance[1] * distance[1])
}
// Crush is clamped to one. The shader clears it below 1e-4. Above that
// threshold binary16 rounds up by at most 1/2048 relative per write. Account
// for that rounding only on applied decay steps, including recovery edits.
pub(super) fn remaining_history(
    previous_recoveries: f64,
    recovery: f64,
    decay: f32,
    reset: bool,
    stamped: bool,
) -> f64 {
    let cutoff = 1.0e-4_f64.ln().abs() / TRAIL_RECOVERY_DECAY_K;
    if stamped {
        return cutoff * recovery;
    }
    if reset || decay == 0. {
        return 0.;
    }
    let applied = -(f64::from(decay) * (1. + 1. / 2048.)).min(1.).ln() / TRAIL_RECOVERY_DECAY_K;
    (previous_recoveries - applied).max(0.) * recovery
}

pub(super) fn should_stamp_live(
    initialized: bool,
    effective_reset: bool,
    prev_elapsed: Option<Duration>,
    time: VirtualTime,
) -> bool {
    // Check zero delta FIRST so cold-init or extent changes while paused never stamp into history.
    if time.delta.is_zero() {
        return false;
    }
    if !initialized || effective_reset {
        return true;
    }
    prev_elapsed.is_none_or(|prev| time.elapsed > prev)
}

pub(super) fn plan_ring_step(
    prev: Option<TrailRingSnapshot>,
    curr_cell: [i64; 2],
    extent_m: f32,
    recovery_seconds: f32,
    time: VirtualTime,
    world_eye_y: f64,
) -> TrailStepDecision {
    let prev = prev.unwrap_or(TrailRingSnapshot {
        initialized: false,
        committed_cell: [0, 0],
        committed_extent: extent_m,
        committed_elapsed: None,
        committed_ref_y: world_eye_y,
        committed_pending_decay_dt: 0.0,
    });
    let extent_changed = prev.initialized && (prev.committed_extent - extent_m).abs() > 1.0e-4;
    let time_rewound = prev
        .committed_elapsed
        .is_some_and(|prev_elapsed| time.elapsed < prev_elapsed);
    let ref_y_jumped =
        prev.initialized && (world_eye_y - prev.committed_ref_y).abs() > REF_Y_REANCHOR_DISTANCE;
    let base_reset = !prev.initialized || extent_changed || time_rewound || ref_y_jumped;

    let raw_shift = if base_reset {
        [0i64, 0i64]
    } else {
        [
            curr_cell[0].saturating_sub(prev.committed_cell[0]),
            curr_cell[1].saturating_sub(prev.committed_cell[1]),
        ]
    };
    let shift_out_of_range = raw_shift[0].saturating_abs() >= i64::from(TRAIL_RESOLUTION)
        || raw_shift[1].saturating_abs() >= i64::from(TRAIL_RESOLUTION);
    let effective_reset = base_reset || shift_out_of_range;
    let shift = if effective_reset {
        [0, 0]
    } else {
        [raw_shift[0] as i32, raw_shift[1] as i32]
    };
    let next_ref_y = if effective_reset {
        world_eye_y
    } else {
        prev.committed_ref_y
    };
    let (decay, next_pending_decay_dt) = if effective_reset {
        (1.0, 0.0)
    } else if time.delta.is_zero() {
        (1.0, prev.committed_pending_decay_dt)
    } else {
        let dt = prev
            .committed_elapsed
            .map_or(0.0, |prev_elapsed| {
                time.elapsed.saturating_sub(prev_elapsed).as_secs_f64()
            })
            .clamp(0.0, MAX_TRAIL_DT_SECONDS);
        resolve_trail_decay(
            prev.committed_pending_decay_dt,
            dt,
            f64::from(recovery_seconds),
        )
    };
    let stamp_live = should_stamp_live(
        prev.initialized,
        effective_reset,
        prev.committed_elapsed,
        time,
    );
    TrailStepDecision {
        effective_reset,
        shift,
        decay,
        next_pending_decay_dt,
        next_ref_y,
        stamp_live,
    }
}
