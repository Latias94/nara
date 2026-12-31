use super::*;
use crate::{PlatformTier, RenderQualityTier, RuntimeRenderProfile};
use MemoryPressureLevel::*;

fn desktop() -> ResolvedRenderConfig {
    RuntimeRenderProfile::for_tier(PlatformTier::Desktop).resolve()
}

#[test]
fn low_resolution_costs_one_rung_per_complete_window() {
    let config = EffectDegradationConfig {
        step_down_frames: 2,
        ..Default::default()
    };
    let mut controller = EffectDegradationController::default();
    for expected in [0, 1, 1, 2, 2, 3, 3, 4, 4, 4] {
        let effects = controller.observe(&config, &desktop(), Nominal, Some(8_750), true);
        assert_eq!(effects.level, expected);
        assert_eq!(effects.allow_ssr, expected == 0);
        assert_eq!(effects.allow_volumetrics, expected < 3);
        assert_eq!(effects.allow_bloom, expected < 4);
        assert_eq!(
            effects.shadow_scale_multiplier,
            [1., 1., 0.75, 0.75, 0.5][usize::from(expected)]
        );
    }
    controller.reset();
    assert_eq!(controller.current_level(), 0);
    assert_eq!(
        controller
            .observe(&config, &desktop(), Nominal, Some(5_000), false)
            .level,
        0
    );
}

#[test]
fn pressure_preempts_recovery_and_never_upgrades_at_a_lower_floor() {
    let config = EffectDegradationConfig {
        step_down_frames: 2,
        elevated_floor: 0,
        critical_floor: 3,
        cooldown_frames: 1,
        ..Default::default()
    };
    let mut controller = EffectDegradationController::default();
    for (pressure, scale, expected) in [
        (Elevated, None, 0),
        (Elevated, Some(10_000), 1),
        (Critical, None, 3),
        (Elevated, Some(10_000), 3),
        (Elevated, None, 4),
        (Critical, None, 4),
        (Nominal, Some(10_000), 3),
    ] {
        assert_eq!(
            controller
                .observe(&config, &desktop(), pressure, scale, false)
                .level,
            expected
        );
    }
}

#[test]
fn deadband_and_missing_samples_break_streaks_and_each_upgrade_needs_a_fresh_cooldown() {
    let config = EffectDegradationConfig {
        step_down_frames: 2,
        cooldown_frames: 3,
        ..Default::default()
    };
    let mut controller = EffectDegradationController::default();
    let mut sample = |scale| {
        controller
            .observe(&config, &desktop(), Nominal, scale, false)
            .level
    };
    for _ in 0..100 {
        for scale in [Some(8_800), Some(8_801), Some(10_000), Some(9_749)] {
            assert_eq!(sample(scale), 0);
        }
    }
    for expected in [0, 1, 1, 2] {
        assert_eq!(sample(Some(8_800)), expected);
    }
    for interruption in [None, Some(0), Some(u16::MAX), Some(9_749), Some(8_799)] {
        for scale in [Some(10_000), Some(10_000), interruption] {
            assert_eq!(sample(scale), 2);
        }
    }
    for expected in [2, 2, 1, 1, 1, 0] {
        assert_eq!(sample(Some(9_750)), expected);
    }
}

#[test]
fn live_ceiling_wins_over_neutral_host_steps() {
    let config = EffectDegradationConfig {
        steps: [EffectDegradationStep::default(); 4],
        ..Default::default()
    };
    let mut profile = desktop();
    profile.quality = RenderQualityTier::Low;
    let low = config.resolve(0, &profile, false);
    assert!(!low.allow_ssr && !low.allow_godrays && !low.allow_planar_reflections);
    assert!(low.gtao_half_resolution);
    profile.quality = RenderQualityTier::Ultra;
    profile.memory.allow_ssr_with_msaa = false;
    let ultra = config.resolve(4, &profile, true);
    assert!(!ultra.allow_ssr && !ultra.gtao_half_resolution);
    assert!(config.resolve(4, &profile, false).allow_ssr);
    assert_eq!(ultra.shadow_scale_multiplier, 1.0);
    assert!(ultra.allow_volumetrics && ultra.allow_bloom);
}

#[test]
fn world_policy_can_lock_bloom_without_preventing_other_cuts() {
    let mut world = World::new();
    let mut config = EffectDegradationConfig::default();
    for step in &mut config.steps {
        step.disable_bloom = false;
        step.bloom_intensity_scale = 1.;
    }
    world.insert_resource(config);
    let effects = desktop().observe_effects(&mut world, Critical, None, false);
    assert!(effects.allow_bloom && !effects.allow_volumetrics);
    assert_eq!(effects.bloom_intensity_scale, 1.);
    assert_eq!(
        world
            .resource::<EffectDegradationController>()
            .current_level(),
        4
    );
    assert_eq!(
        desktop().observe_effects(&mut world, Nominal, None, false),
        effects
    );
}

#[test]
fn malformed_thresholds_floors_and_scales_remain_bounded() {
    let mut config = EffectDegradationConfig {
        step_down_drs_bps: u16::MAX,
        step_up_drs_bps: 0,
        step_down_frames: 0,
        cooldown_frames: 0,
        critical_floor: u8::MAX,
        ..Default::default()
    };
    config.steps[0].shadow_scale_multiplier = f32::NAN;
    config.steps[0].bloom_intensity_scale = f32::INFINITY;
    config.steps[1].shadow_scale_multiplier = -1.;
    config.steps[2].bloom_intensity_scale = 2.;
    let mut controller = EffectDegradationController::default();
    let first = controller.observe(&config, &desktop(), Nominal, Some(7_500), true);
    assert_eq!(first.level, 1);
    assert_eq!(
        (first.shadow_scale_multiplier, first.bloom_intensity_scale),
        (1., 1.)
    );
    let last = controller.observe(&config, &desktop(), Critical, None, true);
    assert_eq!(last.level, 4);
    assert_eq!(
        (last.shadow_scale_multiplier, last.bloom_intensity_scale),
        (0., 1.)
    );
    assert_eq!(
        controller.observe(&config, &desktop(), Nominal, Some(9_999), true),
        last
    );
    assert_eq!(
        controller
            .observe(&config, &desktop(), Nominal, Some(10_000), true)
            .level,
        3
    );
}

#[cfg(feature = "serde")]
#[test]
fn policy_round_trips_with_overrides() {
    let mut config = EffectDegradationConfig {
        cooldown_frames: 73,
        ..Default::default()
    };
    config.steps[2].disable_volumetrics = false;
    let json = serde_json::to_string(&config).unwrap();
    assert_eq!(
        serde_json::from_str::<EffectDegradationConfig>(&json).unwrap(),
        config
    );
    assert_eq!(
        serde_json::from_str::<EffectDegradationConfig>("{}").unwrap(),
        EffectDegradationConfig::default()
    );
}
