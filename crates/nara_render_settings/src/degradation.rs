//! Frame-boundary effect policy. Level zero is the current quality preset.
use crate::{RenderQualityTier, ResolvedRenderConfig};
use nara_core::MemoryPressureLevel;
use nara_ecs::{Resource, World};

/// Additional restrictions at one rung. Leave a field neutral at every step to
/// keep it under host control. Scales cap the tier baseline and never compound.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
pub struct EffectDegradationStep {
    pub disable_ssr: bool,
    pub disable_planar_reflections: bool,
    pub disable_godrays: bool,
    pub disable_volumetrics: bool,
    pub disable_bloom: bool,
    pub gtao_half_resolution: bool,
    pub shadow_scale_multiplier: f32,
    pub bloom_intensity_scale: f32,
}

impl Default for EffectDegradationStep {
    fn default() -> Self {
        Self {
            disable_ssr: false,
            disable_planar_reflections: false,
            disable_godrays: false,
            disable_volumetrics: false,
            disable_bloom: false,
            gtao_half_resolution: false,
            shadow_scale_multiplier: 1.0,
            bloom_intensity_scale: 1.0,
        }
    }
}

/// Thresholds use basis points of native resolution. A zero floor disables
/// the immediate cut. Sustained pressure still steps down.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default, deny_unknown_fields)
)]
pub struct EffectDegradationConfig {
    pub step_down_drs_bps: u16,
    pub step_down_frames: u32,
    pub step_up_drs_bps: u16,
    /// Consecutive healthy frames required for each single step of recovery.
    pub cooldown_frames: u32,
    pub elevated_floor: u8,
    pub critical_floor: u8,
    /// Index zero is the first cut after full quality. Omitting this field keeps
    /// the built-in ladder. Supplying it replaces all four steps together.
    /// Each omitted step field is neutral, so an empty object makes no cut.
    pub steps: [EffectDegradationStep; 4],
}

impl Default for EffectDegradationConfig {
    fn default() -> Self {
        Self {
            step_down_drs_bps: 8_800,
            step_down_frames: 30,
            step_up_drs_bps: 9_750,
            cooldown_frames: 180,
            elevated_floor: 1,
            critical_floor: 4,
            steps: [
                EffectDegradationStep {
                    disable_ssr: true,
                    disable_planar_reflections: true,
                    ..Default::default()
                },
                EffectDegradationStep {
                    shadow_scale_multiplier: 0.75,
                    gtao_half_resolution: true,
                    ..Default::default()
                },
                EffectDegradationStep {
                    disable_volumetrics: true,
                    disable_godrays: true,
                    bloom_intensity_scale: 0.5,
                    ..Default::default()
                },
                EffectDegradationStep {
                    shadow_scale_multiplier: 0.5,
                    disable_bloom: true,
                    ..Default::default()
                },
            ],
        }
    }
}

/// Permissions for authored effects. Apply both multipliers once to the
/// original tier-specific settings. Disabled effects stay disabled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedEffectLadder {
    pub level: u8,
    pub shadow_scale_multiplier: f32,
    pub allow_ssr: bool,
    pub allow_bloom: bool,
    pub bloom_intensity_scale: f32,
    pub gtao_half_resolution: bool,
    pub allow_godrays: bool,
    pub allow_volumetrics: bool,
    pub allow_planar_reflections: bool,
}

impl EffectDegradationConfig {
    /// Resolve a specific level without advancing any history.
    #[must_use]
    pub fn resolve(
        &self,
        level: u8,
        profile: &ResolvedRenderConfig,
        multisampled: bool,
    ) -> ResolvedEffectLadder {
        let tier = profile.quality;
        let mut result = ResolvedEffectLadder {
            level: level.min(self.steps.len() as u8),
            shadow_scale_multiplier: 1.0,
            allow_ssr: profile.allows_ssr(multisampled),
            allow_bloom: true,
            bloom_intensity_scale: 1.0,
            gtao_half_resolution: tier.gtao_half_resolution(),
            allow_godrays: tier.godrays_enabled(),
            allow_volumetrics: true,
            allow_planar_reflections: tier.planar_reflection_enabled(),
        };
        for step in &self.steps[..usize::from(result.level)] {
            result.allow_ssr &= !step.disable_ssr;
            result.allow_planar_reflections &= !step.disable_planar_reflections;
            result.allow_godrays &= !step.disable_godrays;
            result.allow_volumetrics &= !step.disable_volumetrics;
            result.allow_bloom &= !step.disable_bloom;
            result.gtao_half_resolution |= step.gtao_half_resolution;
            // min ignores NaN and caps oversized values at the previous scale.
            result.shadow_scale_multiplier = result
                .shadow_scale_multiplier
                .min(step.shadow_scale_multiplier)
                .max(0.0);
            result.bloom_intensity_scale = result
                .bloom_intensity_scale
                .min(step.bloom_intensity_scale)
                .max(0.0);
        }
        result.allow_bloom &= result.bloom_intensity_scale > 0.0;
        result
    }
}

/// One history per independently controlled view or shared presentation budget.
#[derive(Resource, Clone, Copy, Debug, Default)]
pub struct EffectDegradationController {
    level: u8,
    stressed: u32,
    healthy: u32,
    tier: Option<RenderQualityTier>,
    /// Failed recoveries across each boundary, capped at three doublings.
    retries: [u8; 4],
    trial_age: Option<u32>,
}

impl EffectDegradationController {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    #[must_use]
    pub const fn current_level(&self) -> u8 {
        self.level
    }

    /// Observe once per frame. Missing or invalid scales break both streaks
    /// unless memory is under pressure. Fixed native targets can supply 10,000.
    /// A floor transition starts a fresh observation window. After an upgrade,
    /// watch for a DRS relapse for one base cooldown (at least two down windows).
    /// A relapse doubles the next wait at that boundary up to 8x. A full healthy
    /// base cooldown on the more expensive side clears that boundary's penalty.
    pub fn observe(
        &mut self,
        config: &EffectDegradationConfig,
        profile: &ResolvedRenderConfig,
        pressure: MemoryPressureLevel,
        drs_scale_bps: Option<u16>,
        multisampled: bool,
    ) -> ResolvedEffectLadder {
        use MemoryPressureLevel::*;
        if self.tier != Some(profile.quality) {
            // Preserve the current pressure cut across player quality changes.
            *self = Self {
                level: self.level,
                tier: Some(profile.quality),
                ..Self::default()
            };
        }
        let max = config.steps.len() as u8;
        let cooldown = config.cooldown_frames.max(1);
        let down_frames = config.step_down_frames.max(1);
        let window = cooldown.max(down_frames.saturating_mul(2));
        self.trial_age = self
            .trial_age
            .filter(|age| *age < window)
            .map(|age| age + 1);
        let floor = match pressure {
            Nominal => 0,
            Elevated => config.elevated_floor,
            Critical => config.critical_floor.max(config.elevated_floor),
        }
        .min(max);
        let down = config.step_down_drs_bps.clamp(1, 9_998);
        let up = config.step_up_drs_bps.clamp(down + 2, 10_000);
        let scale = drs_scale_bps.filter(|s| (1..=10_000).contains(s));
        if self.level < floor {
            self.level = floor;
            self.trial_age = None;
            self.stressed = 0;
            self.healthy = 0;
        } else if pressure != Nominal || scale.is_some_and(|s| s <= down) {
            self.healthy = 0;
            self.stressed = self.stressed.saturating_add(1);
            if pressure != Nominal {
                self.trial_age = None;
            }
            if self.stressed >= down_frames {
                if self.trial_age.take().is_some() {
                    let retries = &mut self.retries[usize::from(self.level)];
                    *retries = (*retries + 1).min(3);
                }
                self.level = (self.level + 1).min(max);
                self.stressed = 0;
            }
        } else if scale.is_some_and(|s| s >= up) {
            self.stressed = 0;
            self.healthy = self.healthy.saturating_add(1);
            if self.healthy >= cooldown && self.level < max {
                self.retries[usize::from(self.level)] = 0;
                self.trial_age = None;
            }
            if self.level > 0
                && self.healthy
                    >= cooldown.saturating_mul(1 << self.retries[usize::from(self.level - 1)])
            {
                self.level -= 1;
                self.trial_age = Some(0);
                self.healthy = 0;
            }
        } else {
            self.stressed = 0;
            self.healthy = 0;
        }
        config.resolve(self.level, profile, multisampled)
    }
}

impl ResolvedRenderConfig {
    /// Reserve the shared policy and history during presentation installation
    /// so the first frame does not allocate ECS resource entities.
    pub fn init_effects(world: &mut World) {
        world.init_resource::<EffectDegradationConfig>();
        world.init_resource::<EffectDegradationController>();
    }

    /// Advance the shared world ladder once per frame, reusing any installed
    /// policy and history. Use separate controllers for independent view budgets.
    pub fn observe_effects(
        &self,
        world: &mut World,
        pressure: MemoryPressureLevel,
        drs_scale_bps: Option<u16>,
        multisampled: bool,
    ) -> ResolvedEffectLadder {
        let live = self.effective(world);
        let config = *world.get_resource_or_init::<EffectDegradationConfig>();
        world
            .get_resource_or_init::<EffectDegradationController>()
            .observe(&config, &live, pressure, drs_scale_bps, multisampled)
    }
}

#[cfg(test)]
mod tests;
