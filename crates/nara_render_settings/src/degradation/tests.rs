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

#[test]
fn world_helper_refreshes_both_live_ceilings_on_a_saved_snapshot() {
    let mut world = World::new();
    let snapshot = desktop();
    ResolvedRenderConfig::init_effects(&mut world);
    world.insert_resource(RenderQualityTier::Low);
    let low = snapshot.observe_effects(&mut world, Nominal, Some(10_000), false);
    assert!(!low.allow_ssr && !low.allow_godrays && !low.allow_planar_reflections);
    world.insert_resource(RenderQualityTier::Ultra);
    let mut budget = snapshot.memory;
    budget.allow_ssr_with_msaa = false;
    world.insert_resource(budget);
    assert!(
        !snapshot
            .observe_effects(&mut world, Nominal, None, true)
            .allow_ssr
    );
    assert!(
        snapshot
            .observe_effects(&mut world, Nominal, None, false)
            .allow_ssr
    );
}

#[cfg(feature = "serde")]
#[test]
fn policy_rejects_typos_and_replaces_the_entire_ladder() {
    let parse = serde_json::from_str::<EffectDegradationConfig>;
    for invalid in [
        r#"{"sustained_frames":1}"#,
        r#"{"steps":[{},{},{},{"disable_blom":true}]}"#,
        r#"{"steps":[{}]}"#,
        r#"{"steps":[]}"#,
    ] {
        assert!(parse(invalid).is_err(), "{invalid}");
    }
    let partial = parse(r#"{"step_down_frames":1}"#).unwrap();
    assert_eq!(partial.step_down_frames, 1);
    assert_eq!(partial.steps, EffectDegradationConfig::default().steps);
    let replacement = parse(r#"{"steps":[{},{},{},{"disable_bloom":true}]}"#).unwrap();
    let result = replacement.resolve(4, &desktop(), true);
    assert!(result.allow_ssr && result.allow_volumetrics && !result.allow_bloom);
    assert_eq!(result.shadow_scale_multiplier, 1.0);
}

#[test]
fn closed_loop_ssr_relapses_double_the_wait_and_stable_recovery_forgives_them() {
    let mut profile = desktop();
    profile.quality = RenderQualityTier::Ultra;
    let mut drs = crate::DynamicResolutionController::default();
    let mut policy = profile.quality.dynamic_resolution_defaults();
    policy.enabled = true;
    let config = EffectDegradationConfig::default();
    let mut controller = EffectDegradationController::default();
    let mut effects = config.resolve(0, &profile, true);
    let mut healthy = 0;
    let mut upgrades = 0u32;
    for _ in 0..6000 {
        let scale = drs.current_scale();
        let cost = if effects.allow_ssr { 21.0 } else { 11.0 };
        let scale = drs.record_gpu_frame_ms(&policy, cost * scale * scale);
        let bps = (scale * 10_000.).round() as u16;
        healthy = if !effects.allow_ssr && bps >= config.step_up_drs_bps {
            healthy + 1
        } else {
            0
        };
        let next = controller.observe(&config, &profile, Nominal, Some(bps), true);
        assert!(next.level <= 1);
        if next.allow_ssr && !effects.allow_ssr {
            assert_eq!(healthy, config.cooldown_frames << upgrades.min(3u32));
            upgrades += 1;
            if upgrades == 5 {
                break;
            }
        }
        effects = next;
    }
    assert_eq!(upgrades, 5);
    assert_eq!(controller.retries, [3, 0, 0, 0]);
    let mut changed = controller;
    changed.observe(&config, &desktop(), Nominal, None, true);
    assert_eq!(changed.retries, [0; 4]);
    for _ in 0..config.cooldown_frames - 1 {
        controller.observe(&config, &profile, Nominal, Some(10_000), true);
    }
    assert_eq!(controller.retries[0], 3);
    controller.observe(&config, &profile, Nominal, Some(10_000), true);
    assert_eq!(controller.retries, [0; 4]);
}

#[test]
fn relapse_history_is_local_to_one_boundary_and_expires_without_penalizing_late_load() {
    let config = EffectDegradationConfig {
        step_down_frames: 1,
        cooldown_frames: 3,
        ..Default::default()
    };
    let mut controller = EffectDegradationController::default();
    let sample = |controller: &mut EffectDegradationController, bps| {
        controller
            .observe(&config, &desktop(), Nominal, Some(bps), true)
            .level
    };
    for (bps, level) in [
        (8000, 1),
        (8000, 2),
        (10000, 2),
        (10000, 2),
        (10000, 1),
        (8000, 2),
    ] {
        assert_eq!(sample(&mut controller, bps), level);
    }
    assert_eq!(controller.retries, [0, 1, 0, 0]);
    let mut reset = controller;
    reset.reset();
    assert_eq!(reset.retries, [0; 4]);
    for expected in [2, 2, 2, 2, 2, 1] {
        assert_eq!(sample(&mut controller, 10000), expected);
    }
    for _ in 0..3 {
        assert_eq!(sample(&mut controller, 9000), 1);
    }
    assert_eq!(sample(&mut controller, 8000), 2);
    assert_eq!(controller.retries, [0, 1, 0, 0]);
    for expected in [2, 2, 2, 2, 2, 1, 1, 1, 0] {
        assert_eq!(sample(&mut controller, 10000), expected);
    }
    assert_eq!(controller.retries, [0; 4]);
}
