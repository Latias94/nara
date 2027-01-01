use crate::{PlatformTier, RenderMemoryBudget, RenderQualityTier};

/// Shader ABI available on the opened device, independent of residency policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuShaderContract {
    /// Below WebGPU Core. Admit each pipeline against the actual limits.
    Restricted,
    /// WebGPU Core with four groups and eight storage buffers per stage.
    #[default]
    PortableWebGpu,
    /// Native capabilities promoted within verified adapter limits.
    Native,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RenderBudgetPreset {
    /// Tile-based mobile GPUs and low-memory devices.
    CompactTbdr,
    /// Unified-memory handhelds, laptops and browsers.
    BalancedUma,
    /// Discrete workstation and desktop GPUs.
    Desktop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RuntimeRenderProfile {
    pub contract: GpuShaderContract,
    pub budget: RenderBudgetPreset,
}

/// Effective snapshot at host installation. The live ECS budget and quality resources own
/// subsequent policy changes. Use effective() to refresh a snapshot after editing either.
#[derive(Clone, Copy, Debug, PartialEq, Eq, nara_ecs::Resource)]
pub struct ResolvedRenderConfig {
    /// Planning estimate including driver headroom. Only the category limits in memory are enforced.
    pub total_target_bytes: u64,
    pub memory: RenderMemoryBudget,
    pub quality: RenderQualityTier,
}

impl RenderMemoryBudget {
    /// Live host settings take priority over the installed snapshot. Unconfigured
    /// worlds use the platform budget before any renderer-local retention cap.
    #[must_use]
    pub fn effective(world: &nara_ecs::World) -> Self {
        Self::configured(world).unwrap_or_else(Self::for_target)
    }

    /// Scale disposable world and VFX storage from the live baseline on every extraction.
    /// Critical pressure also releases all hidden particle pools.
    #[must_use]
    pub fn effective_for_pressure(mut self, pressure: nara_core::MemoryPressureLevel) -> Self {
        use nara_core::MemoryPressureLevel::*;
        let divisor = match pressure {
            Nominal => return self,
            Elevated => 2,
            Critical => 4,
        };
        self.ocean_budget_bytes = Some(self.resolved_ocean_budget_bytes() / divisor);
        self.foliage_trail_budget_bytes =
            Some(self.resolved_foliage_trail_budget_bytes() / divisor);
        self.vfx_gpu_budget_bytes = Some(self.resolved_vfx_gpu_budget_bytes() / divisor);
        self.vfx_hidden_pool_budget_bytes = Some(if pressure == Critical {
            0
        } else {
            self.resolved_vfx_hidden_pool_budget_bytes() / divisor
        });
        self
    }

    /// Returns the explicit policy, if installed by the host.
    #[must_use]
    pub fn configured(world: &nara_ecs::World) -> Option<Self> {
        world.get_resource::<Self>().copied().or_else(|| {
            world
                .get_resource::<ResolvedRenderConfig>()
                .map(|config| config.memory)
        })
    }
}

/// Renderer policy restored before resolving the host snapshot.
#[derive(Clone, Copy, Default, nara_ecs::Resource)]
pub struct IdleTextureCap(pub Option<u64>);
impl IdleTextureCap {
    pub fn resolve(
        self,
        world: &nara_ecs::World,
        fallback: RenderMemoryBudget,
    ) -> RenderMemoryBudget {
        self.apply(RenderMemoryBudget::configured(world).unwrap_or(fallback))
    }

    #[must_use]
    pub fn apply(self, mut budget: RenderMemoryBudget) -> RenderMemoryBudget {
        if let Some(cap) = self.0 {
            budget.idle_texture_budget_bytes = budget.idle_texture_budget_bytes.min(cap);
        }
        budget
    }
}
impl ResolvedRenderConfig {
    /// Resolve memory and quality independently, including worlds without a host.
    #[must_use]
    pub fn for_world(world: &nara_ecs::World) -> Self {
        world
            .get_resource::<Self>()
            .copied()
            .unwrap_or_else(|| RuntimeRenderProfile::for_tier(PlatformTier::for_target()).resolve())
            .effective(world)
    }

    #[must_use]
    pub fn allows_ssr(self, multisampled: bool) -> bool {
        self.quality != RenderQualityTier::Low && (!multisampled || self.memory.allow_ssr_with_msaa)
    }

    #[must_use]
    pub fn effective(mut self, world: &nara_ecs::World) -> Self {
        self.memory = world
            .get_resource::<IdleTextureCap>()
            .copied()
            .unwrap_or_default()
            .resolve(world, self.memory);
        if let Some(&quality) = world.get_resource() {
            self.quality = quality;
        }
        self
    }
}

const MIB: u64 = 1 << 20;

impl RuntimeRenderProfile {
    #[must_use]
    pub const fn for_tier(tier: PlatformTier) -> Self {
        use RenderBudgetPreset::*;
        let (contract, budget) = match tier {
            PlatformTier::Desktop => (GpuShaderContract::Native, Desktop),
            PlatformTier::WasmStandard => (GpuShaderContract::PortableWebGpu, BalancedUma),
            PlatformTier::WasmConstrained | PlatformTier::MinimalTest => {
                (GpuShaderContract::PortableWebGpu, CompactTbdr)
            }
        };
        Self { contract, budget }
    }

    #[must_use]
    pub const fn resolve(self) -> ResolvedRenderConfig {
        ResolvedRenderConfig {
            total_target_bytes: match self.budget {
                RenderBudgetPreset::CompactTbdr => 256 * MIB,
                RenderBudgetPreset::BalancedUma => 768 * MIB,
                RenderBudgetPreset::Desktop => 2048 * MIB,
            },
            memory: RenderMemoryBudget::for_preset(self.budget),
            quality: RenderQualityTier::default_for_preset(self.budget),
        }
    }
}

impl RenderQualityTier {
    #[must_use]
    pub const fn default_for_preset(preset: RenderBudgetPreset) -> Self {
        match preset {
            RenderBudgetPreset::CompactTbdr => Self::Low,
            RenderBudgetPreset::BalancedUma => Self::Medium,
            RenderBudgetPreset::Desktop => Self::High,
        }
    }
}

impl RenderMemoryBudget {
    #[must_use]
    pub const fn for_preset(preset: RenderBudgetPreset) -> Self {
        match preset {
            RenderBudgetPreset::CompactTbdr => Self {
                idle_texture_budget_bytes: 96 * MIB,
                mesh_pool_max_bytes: Some(16 * MIB),
                sampled_image_budget_bytes: Some(64 * MIB),
                frame_ring_budget_bytes: Some(12 * MIB),
                scalar_atlas_budget_bytes: Some(4 * MIB),
                ..Self::wasm_constrained()
            },
            RenderBudgetPreset::BalancedUma => Self {
                idle_texture_budget_bytes: 288 * MIB,
                staging_bytes_per_frame: Some(16 * MIB as usize),
                mesh_pool_max_bytes: Some(64 * MIB),
                frame_ring_budget_bytes: Some(32 * MIB),
                scalar_atlas_budget_bytes: Some(8 * MIB),
                ..Self::wasm_standard()
            },
            RenderBudgetPreset::Desktop => Self {
                idle_texture_budget_bytes: Self::DEFAULT_IDLE_BUDGET_BYTES,
                sampled_image_budget_bytes: Some(768 * MIB),
                frame_ring_budget_bytes: Some(128 * MIB),
                scalar_atlas_budget_bytes: Some(32 * MIB),
                ..Self::desktop()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_caps_scale_without_rounding_up_or_compounding() {
        use nara_core::MemoryPressureLevel::*;
        let mut world = nara_ecs::World::new();
        world.insert_resource(RuntimeRenderProfile::for_tier(PlatformTier::MinimalTest).resolve());
        let config = ResolvedRenderConfig::for_world(&world);
        assert!(!config.allows_ssr(false) && !config.allows_ssr(true));
        world.insert_resource(RenderQualityTier::High);
        let config = ResolvedRenderConfig::for_world(&world);
        assert!(config.allows_ssr(false) && !config.allows_ssr(true));
        for cap in [0, 1, 101] {
            world.insert_resource(RenderMemoryBudget {
                ocean_budget_bytes: Some(cap),
                foliage_trail_budget_bytes: Some(cap),
                vfx_gpu_budget_bytes: Some(cap),
                vfx_hidden_pool_budget_bytes: Some(cap),
                ..RenderMemoryBudget::desktop()
            });
            for (pressure, expected) in [
                (Nominal, cap),
                (Elevated, cap / 2),
                (Critical, cap / 4),
                (Nominal, cap),
            ] {
                let live = ResolvedRenderConfig::for_world(&world);
                assert!(live.allows_ssr(true));
                let b = live.memory.effective_for_pressure(pressure);
                assert_eq!(
                    [
                        b.resolved_ocean_budget_bytes(),
                        b.resolved_foliage_trail_budget_bytes(),
                        b.resolved_vfx_gpu_budget_bytes()
                    ],
                    [expected; 3]
                );
                assert_eq!(
                    b.resolved_vfx_hidden_pool_budget_bytes(),
                    if pressure == Critical { 0 } else { expected }
                );
            }
        }
    }

    #[test]
    fn subsystem_limits_follow_the_preset_and_live_overrides() {
        use RenderBudgetPreset::*;
        let mut world = nara_ecs::World::new();
        for (tier, preset, ocean, trail, gpu, hidden, decoded, slots) in [
            (PlatformTier::Desktop, Desktop, 96, 64, 256, 32, 96, 3),
            (
                PlatformTier::WasmStandard,
                BalancedUma,
                48,
                32,
                96,
                16,
                48,
                3,
            ),
            (
                PlatformTier::WasmConstrained,
                CompactTbdr,
                16,
                8,
                32,
                4,
                24,
                2,
            ),
            (PlatformTier::MinimalTest, CompactTbdr, 16, 8, 32, 4, 24, 2),
        ] {
            let config = RuntimeRenderProfile::for_tier(tier).resolve();
            world.insert_resource(config);
            for memory in [
                RenderMemoryBudget::effective(&world),
                RenderMemoryBudget::for_tier(tier),
            ] {
                assert_eq!(memory.preset, preset);
                assert_eq!(
                    memory.reflection_capture_budget_bytes,
                    match preset {
                        Desktop => 64 * MIB,
                        BalancedUma => 16 * MIB,
                        CompactTbdr => 8 * MIB,
                    }
                );
                assert_eq!(memory.ocean_budget_bytes, Some(ocean * MIB));
                assert_eq!(memory.foliage_trail_budget_bytes, Some(trail * MIB));
                assert_eq!(memory.vfx_gpu_budget_bytes, Some(gpu * MIB));
                assert_eq!(memory.vfx_hidden_pool_budget_bytes, Some(hidden * MIB));
                assert_eq!(memory.video_decoded_budget_bytes, Some(decoded * MIB));
                assert_eq!(memory.video_upload_slots, Some(slots));
            }
        }
        let mut live = RenderMemoryBudget::effective(&world);
        live.reflection_capture_budget_bytes = 1024;
        live.ocean_budget_bytes = Some(0);
        live.foliage_trail_budget_bytes = Some(1);
        live.vfx_gpu_budget_bytes = Some(2);
        live.vfx_hidden_pool_budget_bytes = Some(3);
        live.video_decoded_budget_bytes = Some(4);
        live.video_upload_slots = Some(usize::MAX);
        world.insert_resource(live);
        let resolved = world
            .resource::<ResolvedRenderConfig>()
            .effective(&world)
            .memory;
        assert_eq!(resolved, RenderMemoryBudget::effective(&world));
        assert_eq!(resolved.preset, CompactTbdr);
        assert_eq!(resolved.reflection_capture_budget_bytes, 1024);
        assert_eq!(resolved.resolved_ocean_budget_bytes(), 0);
        assert_eq!(resolved.resolved_foliage_trail_budget_bytes(), 1);
        assert_eq!(resolved.resolved_vfx_gpu_budget_bytes(), 2);
        assert_eq!(resolved.resolved_vfx_hidden_pool_budget_bytes(), 3);
        assert_eq!(resolved.resolved_video_decoded_budget_bytes(), 4);
        assert_eq!(resolved.resolved_video_upload_slots(), 3);
        live.video_upload_slots = Some(0);
        assert_eq!(live.resolved_video_upload_slots(), 2);
    }

    #[test]
    fn residency_policy_is_independent_of_shader_contract() {
        use RenderBudgetPreset::*;
        for (budget, total, idle, active, ui) in [
            (CompactTbdr, 256, 96, 96, 8),
            (BalancedUma, 768, 288, 288, 24),
            (Desktop, 2048, 512, 768, 64),
        ] {
            for contract in [
                GpuShaderContract::Restricted,
                GpuShaderContract::PortableWebGpu,
                GpuShaderContract::Native,
            ] {
                let config = RuntimeRenderProfile { contract, budget }.resolve();
                assert_eq!(config.memory.preset, budget);
                assert_eq!(config.total_target_bytes, total * MIB);
                assert_eq!(config.memory.max_active_texture_bytes, Some(active * MIB));
                assert_eq!(config.memory.max_total_ui_atlas_bytes, Some(ui * MIB));
                for pixels in [1920 * 1080, 2622 * 1206, 3840 * 2160, u64::MAX] {
                    assert_eq!(config.memory.for_surfaces(pixels), idle * MIB);
                }
            }
        }
    }
}
