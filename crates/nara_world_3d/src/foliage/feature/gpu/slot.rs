use super::*;
pub(super) fn clipped_capacity(limit: u32, x: u32, z: u32) -> Option<u32> {
    Some(limit.min(x.checked_mul(z)?))
}

// Keep small patches exact. Larger allocations grow in eight tiers per octave;
// the shader still caps output at the exact clipped candidate count.
pub(super) fn blade_capacity_tier(count: u32, limit: u32) -> u32 {
    if count < 256 {
        return count.min(limit);
    }
    let step = 1 << (count.ilog2() - 3);
    count
        .checked_next_multiple_of(step)
        .unwrap_or(limit)
        .min(limit)
}

pub(super) type CullCacheKey = ([HeightfieldKey; 2], TerrainSplatKey);
pub(super) type CullPage = (CullCacheKey, Option<GpuAllocationId>, wgpu::BindGroup);

pub(super) struct Slot {
    pub(super) parameters: wgpu::Buffer,
    pub(super) blades: MeteredAllocation<wgpu::Buffer>,
    pub(super) indirect: wgpu::Buffer,
    pub(super) render: wgpu::BindGroup,
    pub(super) cull: [Option<CullPage>; 2],
    pub(super) cull_next: usize,
    pub(super) motion: Option<(MotionGroupKey, usize, wgpu::BindGroup)>,
    pub(super) needs_coverage: bool,
    pub(super) last_used: LastUse,
    lower_demand: ShrinkTracker,
    // A speculative shrink must not throw away the committed allocation on abort.
    before_shrink: Option<(MeteredAllocation<wgpu::Buffer>, wgpu::BindGroup)>,
}

impl Slot {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        layout: &wgpu::BindGroupLayout,
        capacity: u32,
        budget: &GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        let parameters = gpu.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_foliage3d_uniform"),
            size: size_of::<FoliageUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let blades = blade_buffer(gpu, capacity, budget)?;
        let indirect = immutable_buffer(
            gpu,
            "nara_foliage3d_indirect",
            wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::INDIRECT
                | wgpu::BufferUsages::COPY_DST,
            bytemuck::bytes_of(&INDIRECT_INITIAL),
        )?;
        let render = bind_buffers(
            gpu.device(),
            "nara_foliage3d_draw",
            layout,
            [&parameters, blades.get(gpu.gpu_context().epoch())?],
        );
        Ok(Self {
            parameters,
            blades,
            indirect,
            render,
            cull: [None, None],
            cull_next: 0,
            motion: None,
            needs_coverage: false,
            last_used: Default::default(),
            lower_demand: Default::default(),
            before_shrink: None,
        })
    }

    pub(super) fn settle(&mut self, now: Option<u64>) -> bool {
        if let Some((blades, render)) = self.before_shrink.take() {
            if now.is_none() {
                self.blades = blades;
                self.render = render;
                self.cull = [None, None];
            } else {
                self.lower_demand = Default::default();
            }
        }
        self.lower_demand
            .settle(now.is_some(), (self.blades.bytes() / BLADE_SIZE) as u32);
        self.last_used.retain(now, POLICY)
    }
    pub(super) fn resize_if_needed(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        layout: &wgpu::BindGroupLayout,
        capacity: u32,
        budget: &GpuByteBudget,
    ) -> Result<(), WgpuRenderError> {
        let resident = (self.blades.bytes() / BLADE_SIZE) as u32;
        self.last_used.touch();
        if let Some(replacement) = self.lower_demand.request(resident, capacity, POLICY) {
            let blades = match blade_buffer(gpu, replacement, budget) {
                Ok(blades) => blades,
                Err(WgpuRenderError::ByteBudget { .. }) if replacement < resident => {
                    // Shrinking is optional: retain the live buffer instead of livelocking under tight budgets.
                    self.lower_demand = Default::default();
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            let render = bind_buffers(
                gpu.device(),
                "nara_foliage3d_draw",
                layout,
                [&self.parameters, blades.get(gpu.gpu_context().epoch())?],
            );
            let old = (
                std::mem::replace(&mut self.blades, blades),
                std::mem::replace(&mut self.render, render),
            );
            if replacement < resident {
                self.before_shrink = Some(old);
            }
            self.cull = [None, None];
        }
        Ok(())
    }
}

pub(super) fn blade_buffer(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    capacity: u32,
    budget: &GpuByteBudget,
) -> Result<MeteredAllocation<wgpu::Buffer>, WgpuRenderError> {
    gpu.uploads().create_buffer(
        &wgpu::BufferDescriptor {
            label: Some("nara_foliage3d_blades"),
            size: u64::from(capacity) * BLADE_SIZE,
            usage: wgpu::BufferUsages::STORAGE,
            mapped_at_creation: false,
        },
        Some(budget),
    )
}
pub(super) struct CullScratch {
    pub(super) buffer: MeteredAllocation<wgpu::Buffer>,
    pub(super) workgroups: u32,
    pub(super) bindings: wgpu::BindGroup,
}
