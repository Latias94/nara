//! Pressure policy, sampled image residency and idle texture budgets.

use super::*;

/// Optional game pressure floor, independent of platform warnings and suspension.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, nara_ecs::Resource)]
pub struct RenderMemoryPressure(pub nara_core::MemoryPressureLevel);

// Extraction borrows the world immutably. Keep the observed platform pressure
// local to this renderer call, including nested extractions and early returns.
thread_local! {
    static EXTRACTION_PRESSURE: std::cell::Cell<Option<(nara_ecs::bevy_ecs::world::WorldId, MemoryPressureLevel)>> = const { std::cell::Cell::new(None) };
}
pub(super) struct PressureScope(Option<(nara_ecs::bevy_ecs::world::WorldId, MemoryPressureLevel)>);
impl Drop for PressureScope {
    fn drop(&mut self) {
        EXTRACTION_PRESSURE.set(self.0);
    }
}
impl RenderMemoryPressure {
    /// World and particle budgets for this extraction, including platform pressure.
    pub fn budget(world: &World) -> RenderMemoryBudget {
        let pressure = EXTRACTION_PRESSURE
            .get()
            .filter(|(id, _)| *id == world.id())
            .map_or_else(
                || world.get_resource::<Self>().copied().unwrap_or_default().0,
                |(_, level)| level,
            );
        RenderMemoryBudget::effective(world).effective_for_pressure(pressure)
    }
}

#[derive(Default)]
pub(super) struct PressureState {
    suspended: bool,
    world: Option<nara_ecs::bevy_ecs::world::WorldId>,
    serial: u64,
    service: Option<(
        nara_window::MemoryPressureLevel,
        nara_ecs::bevy_ecs::change_detection::Tick,
    )>,
    platform: MemoryPressureLevel,
    effective: MemoryPressureLevel,
}

fn map_pressure(level: nara_window::MemoryPressureLevel) -> MemoryPressureLevel {
    use nara_window::MemoryPressureLevel as Platform;
    match level {
        Platform::Normal => MemoryPressureLevel::Nominal,
        Platform::Warning => MemoryPressureLevel::Elevated,
        Platform::Critical => MemoryPressureLevel::Critical,
    }
}
impl PressureState {
    fn observe(&mut self, world: &World, fallback: MemoryPressureLevel) -> MemoryPressureLevel {
        use nara_window::{ApplicationPhase, LifecycleStateMachine, PlatformServiceState};
        if self.world != Some(world.id()) {
            *self = Self {
                world: Some(world.id()),
                suspended: self.suspended,
                ..Default::default()
            };
        }
        let machine = world.get_resource::<LifecycleStateMachine>();
        let state = world.get_resource::<PlatformServiceState>();
        let service = state
            .zip(world.get_resource_change_ticks::<PlatformServiceState>())
            .map(|(s, t)| (s.memory_pressure, t.changed));
        let (serial, level, peak) = machine
            .map(|m| m.cache_trims_since(self.serial))
            .unwrap_or_default();
        // A newly committed event wins over a stale frame-ingress mirror. Once consumed,
        // an independent subsequent service write can override it in either direction.
        if self.serial != serial && level.is_some() {
            self.platform = map_pressure(level.unwrap_or_default());
        } else if service != self.service || serial == 0 {
            self.platform = map_pressure(service.map(|s| s.0).or(level).unwrap_or_default());
        }
        self.serial = serial;
        self.service = service;
        self.effective = if self.suspended
            || machine.is_some_and(|m| {
                matches!(
                    m.application(),
                    ApplicationPhase::Suspended | ApplicationPhase::Background
                )
            })
            || state.is_some_and(|s| !s.is_foreground)
        {
            MemoryPressureLevel::Critical
        } else {
            self.platform.max(
                world
                    .get_resource::<RenderMemoryPressure>()
                    .map_or(fallback, |p| p.0),
            )
        };
        map_pressure(peak)
    }
}

impl PressureScope {
    pub(super) fn enter(world: &World, pressure: MemoryPressureLevel) -> Self {
        Self(EXTRACTION_PRESSURE.replace(Some((world.id(), pressure))))
    }
}

impl Renderer {
    /// Returns None when the backend does not report suballocations.
    pub fn residency_snapshot(&self) -> Option<crate::gpu::GpuResidencySnapshot> {
        let report = self.context.device().generate_allocator_report()?;
        Some(crate::gpu::GpuResidencySnapshot {
            active_bytes: report.total_allocated_bytes,
            reserved_bytes: report.total_reserved_bytes,
        })
    }

    pub fn texture_cache_stats(&self) -> TextureCacheStats {
        self.resources.textures.stats()
    }

    /// Sets the current GPU memory pressure level (`Elevated` adds +1 mip bias; `Critical`
    /// clamps unpinned textures toward their tail). Overridden by [`RenderMemoryPressure`] when
    /// present in the ECS [`World`].
    pub fn set_memory_pressure(&mut self, pressure: nara_core::MemoryPressureLevel) {
        self.pressure_override = pressure;
        self.resources.set_pressure(pressure);
        self.refresh_memory_budget(None);
    }

    /// Apply host lifecycle changes even when there is no drawable surface.
    pub fn sync_memory_pressure(&mut self, world: &World, suspended: bool) {
        self.pressure.suspended = suspended;
        self.update_memory_pressure(world);
    }

    pub fn effective_memory_pressure(&self) -> MemoryPressureLevel {
        self.pressure.effective
    }

    pub fn effective_memory_budget(&self, world: &World) -> RenderMemoryBudget {
        self.idle_texture_cap()
            .apply(RenderMemoryBudget::effective(world))
    }
    pub fn idle_texture_cap(&self) -> nara_render_settings::IdleTextureCap {
        nara_render_settings::IdleTextureCap(self.idle_budget_override)
    }
    pub(super) fn update_memory_pressure(&mut self, world: &World) {
        let peak = self.pressure.observe(world, self.pressure_override);
        let budget = self.effective_memory_budget(world);
        if peak > self.pressure.effective {
            self.apply_pressure(peak, budget);
        }
        self.apply_pressure(self.pressure.effective, budget);
    }

    fn apply_pressure(&mut self, pressure: MemoryPressureLevel, budget: RenderMemoryBudget) {
        self.resources.set_pressure(pressure);
        self.refresh_memory_budget(Some(&budget));
        self.passes
            .apply_overlay_budget(budget.max_total_ui_atlas_bytes, pressure);
    }

    /// Returns sampled-image mip residency counters on this renderer.
    #[must_use]
    pub fn mip_residency_stats(&self) -> crate::gpu::MipResidencyStats {
        self.resources.images.mip_residency_stats()
    }

    /// Returns whether the most recent frame deferred texture uploads across the
    /// per-frame staging budget or still holds partially uploaded textures.
    #[must_use]
    pub fn has_deferred_image_uploads(&self) -> bool {
        self.resources.images.has_deferred_uploads()
    }

    /// Submits an explicit mip residency demand to be applied on the next submission's pre-consumer
    /// migration step.
    pub fn submit_mip_demand(&mut self, demand: crate::gpu::ImageMipDemand) {
        self.resources.images.submit_mip_demand(demand);
    }

    /// Submits a continuous quarter-mip residency demand (`floor(lod * 4.0)`).
    pub fn submit_mip_demand_quarter_mips(
        &mut self,
        hash: nara_asset::image::ImageContentHash,
        quarter_mips: u32,
        pinned: bool,
        priority: u32,
    ) {
        self.resources
            .images
            .submit_mip_demand_quarter_mips(hash, quarter_mips, pinned, priority);
    }

    /// Submits a coherent mip residency demand for a `D2Array` texture stack.
    pub fn submit_array_mip_demand(
        &mut self,
        layers: &[nara_asset::image::ImageAsset],
        desired_mip: u32,
        pinned: bool,
        priority: u32,
    ) {
        self.resources
            .images
            .submit_array_mip_demand(layers, desired_mip, pinned, priority);
    }

    /// Returns the currently resident base mip level for a cached sampled image.
    #[must_use]
    pub fn image_resident_base_mip(
        &self,
        hash: nara_asset::image::ImageContentHash,
    ) -> Option<u32> {
        self.resources.images.resident_base_mip(hash)
    }

    /// Returns the currently resident base mip level for a cached 2D image array.
    #[must_use]
    pub fn array_resident_base_mip(&self, layers: &[nara_asset::image::ImageAsset]) -> Option<u32> {
        self.resources.images.array_resident_base_mip(layers)
    }

    /// Returns the current physical revision for a cached sampled image.
    #[must_use]
    pub fn image_physical_revision(
        &self,
        hash: nara_asset::image::ImageContentHash,
    ) -> Option<crate::gpu::PhysicalImageRevision> {
        self.resources.images.physical_revision(hash)
    }

    /// Returns the current physical [`crate::gpu::GpuAllocationId`] for a cached sampled image.
    #[must_use]
    pub fn image_allocation_id(
        &self,
        hash: nara_asset::image::ImageContentHash,
    ) -> Option<crate::gpu::GpuAllocationId> {
        self.resources.images.allocation_id(hash)
    }

    /// Estimated backing memory available for reuse in the transient and history pools.
    pub fn estimated_idle_texture_bytes(&self) -> u64 {
        self.resources.texture_residency().0
    }

    /// Sets the combined idle attachment budget, capping idle history at one quarter and
    /// giving the remaining headroom to transient targets.
    pub fn set_idle_texture_budget_bytes(&mut self, budget_bytes: u64) {
        if let Ok(owner) = self.context.owner() {
            let _ = self.context.collect(&owner);
        }
        self.idle_budget_override = Some(budget_bytes);
        self.refresh_memory_budget(None);
    }

    pub(super) fn refresh_memory_budget(&mut self, budget: Option<&RenderMemoryBudget>) {
        let mut budget = budget.copied().unwrap_or(self.memory_budget);
        if let Some(cap) = self.idle_budget_override {
            budget.idle_texture_budget_bytes = budget.idle_texture_budget_bytes.min(cap);
        }
        self.resources.apply_budget(budget);
    }
}
