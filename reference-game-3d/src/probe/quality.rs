use nara::{
    core::MemoryPressureLevel,
    input::ButtonTransitionPhase,
    prelude::*,
    render_core::{RenderFrameTarget, graph::PassId},
    render_host::ResolvedRenderConfig,
    render_wgpu::{OffscreenRunner, RenderMemoryPressure, RenderReport},
};

use super::{GameResult, MIN_WARM_FRAMES, STEP, WorkAudit, key};
use crate::presentation::GateFog;

fn verify_effects(
    runner: &OffscreenRunner,
    report: &RenderReport,
    target: RenderFrameTarget,
    tier: RenderQualityTier,
    level: usize,
) -> GameResult<()> {
    let world = runner.runtime().world();
    let profile = ResolvedRenderConfig::for_world(world);
    if report.world_instances(target) == 0 || profile.quality != tier {
        return Err(format!("missing Vault draw for {tier} at level {level}").into());
    }
    let mut cameras = world
        .try_query::<(
            &BloomSettings,
            &GtaoSettings,
            &SsrSettings,
            &VolumetricFog3d,
        )>()
        .ok_or("missing survey camera effects")?;
    let (bloom, gtao, ssr, fog) = cameras.single(world)?;
    let gate = world.resource::<GateFog>().0;
    world
        .get::<FogVolume3d>(gate)
        .ok_or("missing gate fog volume")?;
    let local = world
        .get::<RenderLayers>(gate)
        .ok_or("missing gate fog layers")?;
    let shadows = world.resource::<ShadowConfig3d>();
    let shadow_scale = [1., 1., 0.75, 0.75, 0.5][level];
    let expected_ssr = tier >= RenderQualityTier::High && profile.allows_ssr(true) && level == 0;
    let expected_fog = level < 3;
    let expected_bloom = level < 4;
    let gpu = runner.renderer().context();
    let limits = gpu.device().limits();
    let supports_ssr = gpu
        .capabilities()
        .supports_compute_storage_textures_count(1)
        && limits.max_color_attachments >= 3
        && limits.max_color_attachment_bytes_per_sample >= 24;
    let pass = |id| report.pass_ids(target).contains(&PassId(id));
    if !gtao.enabled
        || gtao.half_resolution != (tier.gtao_half_resolution() || level >= 2)
        || !pass("3d.gtao")
        || !pass("3d.csm")
        || shadows.cascade_resolution
            != (1024. * tier.shadow_resolution_scale() * shadow_scale) as u32
        || shadows.shadow_distance != 40. * tier.shadow_distance_scale() * shadow_scale
        || bloom.enabled != expected_bloom
        || pass("nara.bloom.extract") != expected_bloom
        || bloom.intensity != 0.17 * if level >= 3 { 0.5 } else { 1. }
        || fog.enabled != expected_fog
        // The gate and camera fog share the Vault's only froxel scratch atlas.
        || pass("3d.feature_scratch") != (expected_fog && gpu.capabilities().supports_compute_storage_textures_count(2))
        || *local != if expected_fog { RenderLayers::DEFAULT } else { RenderLayers::NONE }
        || fog.grid_dimensions.0[0] != (128. * tier.fog_grid_scale()) as u32
        || ssr.enabled != expected_ssr
        || pass("nara.3d.ssr") != (expected_ssr && supports_ssr)
    {
        return Err(format!("incorrect {tier} effects at level {level}: {bloom:?}, {gtao:?}, {ssr:?}, {shadows:?}, fog={fog:?}, local={local:?}, passes={:?}", report.pass_ids(target)).into());
    }
    Ok(())
}

pub(super) fn verify_transitions(
    runner: &mut OffscreenRunner,
    target: RenderFrameTarget,
    work: &mut WorkAudit,
) -> GameResult<()> {
    let initial = *runner.runtime().world().resource::<RenderQualityTier>();
    let tiers = RenderQualityTier::ALL;
    for index in 1..=tiers.len() {
        let expected = tiers[(initial as usize + index) % tiers.len()];
        key(
            runner.runtime_mut(),
            KeyCode::F6,
            ButtonTransitionPhase::Pressed,
        )?;
        runner.step(STEP)?;
        key(
            runner.runtime_mut(),
            KeyCode::F6,
            ButtonTransitionPhase::Released,
        )?;
        runner.step_frames(4, STEP)?;
        for _ in 0..MIN_WARM_FRAMES {
            let output = runner.step(STEP)?;
            verify_effects(runner, &output.report, target, expected, 0)?;
            work.observe(&output.report, target)?;
        }
    }
    let set_pressure = |runner: &mut OffscreenRunner, level| -> GameResult<()> {
        runner.runtime_mut().with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.resource_mut::<RenderMemoryPressure>().0 = level)
        })?;
        Ok(())
    };
    set_pressure(runner, MemoryPressureLevel::Critical)?;
    // Critical deliberately releases idle textures. Do not charge emergency
    // reallocations to normal steady work.
    let mut textures = 0;
    for _ in 0..4 {
        let output = runner.step(STEP)?;
        verify_effects(runner, &output.report, target, initial, 4)?;
        textures += output.report.work.created_texture_calls;
    }
    if work.budget.is_some() {
        println!("Critical pressure created {textures} textures across four frames");
    }
    set_pressure(runner, MemoryPressureLevel::Nominal)?;
    for level in (0..4).rev() {
        let output = runner.step_frames(180, STEP)?;
        verify_effects(runner, &output.report, target, initial, level)?;
    }
    runner.step_frames(4, STEP)?;
    for _ in 0..MIN_WARM_FRAMES {
        let output = runner.step(STEP)?;
        verify_effects(runner, &output.report, target, initial, 0)?;
        work.observe(&output.report, target)?;
    }
    println!("Relay Vault verified all tiers, Critical cuts and full effect recovery");
    Ok(())
}
