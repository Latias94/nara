use super::*;
use crate::shader::builtin::GPU_PARTICLES_CS_TRAIL_RANK_WORKGROUP_SIZE;

// Keep recipe collection, lazy creation and dispatch on the same blend-specific path.
const PREFIX: usize = 11;
pub(super) fn stages(blend: VfxBlendMode) -> &'static [usize] {
    match blend {
        VfxBlendMode::Additive => &[8, 9],
        VfxBlendMode::Alpha => &[10, PREFIX, 12],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TrailSize {
    pub count: u32,
    pub samples: u32,
    pub bytes: u64,
    pub groups: u32,
}
impl TrailSize {
    pub fn checked(
        t: crate::GpuParticleTrail3d,
        capacity: u32,
        limits: &wgpu::Limits,
    ) -> Result<Self, WgpuRenderError> {
        let count = t.max_trails;
        let samples = t.samples_per_trail;
        let groups =
            dispatch::dispatch_workgroups_1d(count, GPU_PARTICLES_CS_TRAIL_RANK_WORKGROUP_SIZE)[0];
        let bytes = u64::from(count)
            .checked_mul(u64::from(samples))
            .and_then(|v| v.checked_mul(16))
            .ok_or(WgpuRenderError::Capacity("trail points"))?;
        if count == 0
            || count > capacity
            || samples < 2
            || groups > limits.max_compute_workgroups_per_dimension
            || bytes / 16 > u64::from(u32::MAX)
        {
            return Err(WgpuRenderError::Capacity("particle trail pool"));
        }
        let size = Self {
            count,
            samples,
            bytes,
            groups,
        };
        for bytes in size.storage_sizes() {
            check_storage_size(bytes, limits)?;
        }
        Ok(size)
    }
    fn storage_sizes(self) -> [u64; 4] {
        [32 * u64::from(self.count), self.bytes, self.bytes, 16]
    }
    pub fn resident_bytes(self) -> Option<u64> {
        self.storage_sizes()
            .into_iter()
            .try_fold(0u64, u64::checked_add)
    }
    // A previously degraded pool already counts against the budget. Never shrink
    // it again merely because a second copy of that pool would exceed the peak.
    pub fn admit(self, live: Option<Self>, available: u64) -> Option<Self> {
        let retained = live.filter(|s| s.count <= self.count && s.samples <= self.samples);
        if retained == Some(self) {
            return retained;
        }
        let fitted = self.fit(available);
        match (retained, fitted) {
            (Some(old), Some(next)) if next.bytes > old.bytes => Some(next),
            (Some(old), _) => Some(old),
            (None, next) => next,
        }
    }
    pub fn fit(self, available: u64) -> Option<Self> {
        let mut size = self;
        while size.resident_bytes()? > available {
            if size.count > 1 {
                size.count = size.count.div_ceil(2);
                size.groups = dispatch::dispatch_workgroups_1d(
                    size.count,
                    GPU_PARTICLES_CS_TRAIL_RANK_WORKGROUP_SIZE,
                )[0];
            } else if size.samples > 2 {
                size.samples = size.samples.div_ceil(2);
            } else {
                return None;
            }
            size.bytes = u64::from(size.count)
                .checked_mul(u64::from(size.samples))?
                .checked_mul(16)?;
        }
        Some(size)
    }
    pub fn dispatches(self, blend: VfxBlendMode) -> impl Iterator<Item = (usize, u32)> {
        stages(blend)
            .iter()
            .map(move |&i| (i, if i == PREFIX { 1 } else { self.groups }))
    }
}
pub(super) struct TrailPool {
    pub size: TrailSize,
    headers: PoolBuffer,
    points: PoolBuffer,
    segments: PoolBuffer,
    pub indirect: PoolBuffer,
}
impl TrailPool {
    pub fn new(
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        size: TrailSize,
        budget: &GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        let usage = wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST;
        let [headers, points, segments, indirect] = size.storage_sizes();
        Ok(Self {
            size,
            headers: PoolBuffer::new(ctx, headers, usage, budget)?,
            points: PoolBuffer::new(ctx, points, usage, budget)?,
            segments: PoolBuffer::new(ctx, segments, usage, budget)?,
            indirect: PoolBuffer::new(ctx, indirect, usage | wgpu::BufferUsages::INDIRECT, budget)?,
        })
    }
    pub fn retain(&self, ctx: &mut RenderFeature3dPrepare<'_, '_>) {
        for b in [&self.headers, &self.points, &self.segments, &self.indirect] {
            b.retain(ctx);
        }
    }
    pub fn clear(&self, encoder: &mut wgpu::CommandEncoder) {
        for buf in [&self.headers, &self.points, &self.segments, &self.indirect] {
            encoder.clear_buffer(buf, 0, None);
        }
    }
    pub fn bindings(
        &self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniform: &wgpu::Buffer,
        storage: &Storage,
    ) -> wgpu::BindGroup {
        bind_group_with_kind(
            device,
            BindGroupKind::Geometry,
            LABEL,
            layout,
            &[
                entry(0, uniform),
                entry(4, &storage.ranks),
                entry(6, &storage.particles),
                entry(23, &self.headers),
                entry(24, &self.points),
                entry(25, &self.segments),
                entry(26, &self.indirect),
            ],
        )
    }
    pub fn draw_entries(&self) -> [wgpu::BindGroupEntry<'_>; 2] {
        [entry(27, &self.points), entry(28, &self.segments)]
    }
}
fn entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}
pub(crate) fn trail_layout_entries() -> [wgpu::BindGroupLayoutEntry; 7] {
    [0, 4, 6, 23, 24, 25, 26].map(|binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        count: None,
        ty: wgpu::BindingType::Buffer {
            ty: if binding == 0 {
                wgpu::BufferBindingType::Uniform
            } else {
                wgpu::BufferBindingType::Storage {
                    read_only: binding == 6,
                }
            },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
    })
}
pub(crate) fn draw_entries(ribbon: bool) -> Vec<wgpu::BindGroupLayoutEntry> {
    let (_, draw) = particle_layout_entries();
    let mut entries: Vec<_> = draw
        .into_iter()
        .filter(|e| !(e.binding == 8 || ribbon && e.binding == 7))
        .collect();
    if ribbon {
        for binding in [27, 28] {
            entries.push(wgpu::BindGroupLayoutEntry { binding, ..draw[2] });
        }
    }
    entries
}
