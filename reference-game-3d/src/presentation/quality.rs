//! Display-frame controls for the survey camera. Fixed input and the run never read these.
use std::sync::Arc;

use nara::{
    asset::MemoryLedgerResource,
    core::{MemoryDomainClass, MemoryPressureLevel},
    prelude::*,
    render_host::{RenderConfigCustomizer, ResolvedRenderConfig, desktop::DesktopGpuHealth},
    render_wgpu::{GpuShaderContract, RenderBudgetPreset, RenderMemoryPressure},
    window::{MemoryPressureLevel as PlatformPressure, PlatformServiceState},
};

use crate::GameResult;
use MemoryPressureLevel::Nominal;

#[derive(Resource)]
pub(crate) struct GateFog(pub Entity);

fn customize(contract: GpuShaderContract, config: &mut ResolvedRenderConfig) {
    // The vault keeps four coverage samples. Reserve the extra reflection
    // attachments for desktop budgets with a full shader contract.
    if contract == GpuShaderContract::Restricted {
        config.quality = RenderQualityTier::Low;
    }
    config.memory.allow_ssr_with_msaa &= contract != GpuShaderContract::Restricted
        && config.memory.preset == RenderBudgetPreset::Desktop;
}

fn pressure(world: &World) -> MemoryPressureLevel {
    let platform =
        world
            .get_resource::<PlatformServiceState>()
            .map_or(Nominal, |state| match state.memory_pressure {
                PlatformPressure::Normal => Nominal,
                PlatformPressure::Warning => MemoryPressureLevel::Elevated,
                PlatformPressure::Critical => MemoryPressureLevel::Critical,
            });
    let ledger = world
        .get_resource::<MemoryLedgerResource>()
        .map_or(Nominal, |ledger| {
            ledger.pressure(MemoryDomainClass::GpuResident)
        });
    let floor = world
        .get_resource::<RenderMemoryPressure>()
        .map_or(Nominal, |p| p.0);
    platform.max(ledger).max(floor)
}

fn scale_bps(world: &World) -> Option<u16> {
    if !world.resource::<HostDynamicResolutionPolicy>().0.enabled {
        return Some(10_000);
    }
    world
        .get_resource::<DesktopGpuHealth>()?
        .drs_scale
        .filter(|s| (0.25..=1.0).contains(s))
        .map(|s| (s * 10_000.0).round() as u16)
}

fn apply_tier(world: &mut World, tier: RenderQualityTier, window: bool) {
    world.insert_resource(HostDynamicResolutionPolicy(DynamicResolutionConfig {
        enabled: window,
        ..tier.dynamic_resolution_defaults()
    }));
    world.insert_resource(FramePacingConfig {
        max_frames_in_flight: if tier == RenderQualityTier::Low { 1 } else { 2 },
    });
}

fn vault_shadows(tier: RenderQualityTier, scale: f32) -> ShadowConfig3d {
    let mut shadows = ShadowConfig3d::default()
        .with_shadow_distance(40.0)
        .with_quality_tier(tier);
    shadows.shadow_distance *= scale;
    shadows.cascade_resolution = (shadows.cascade_resolution as f32 * scale).round() as u32;
    shadows.local_shadow_resolution =
        (shadows.local_shadow_resolution as f32 * scale).round() as u32;
    shadows
}

fn apply_fog(world: &mut World, camera: Entity, tier: RenderQualityTier, enabled: bool) {
    if let Some(mut fog) = world.get_mut::<VolumetricFog3d>(camera) {
        fog.enabled = enabled;
        fog.grid_dimensions.0 = VolumetricFog3d::default()
            .grid_dimensions
            .0
            .map(|n| (n as f32 * tier.fog_grid_scale()).round() as u32);
    }
    // A local volume alone would still allocate the froxel grid.
    if let Some(&GateFog(entity)) = world.get_resource::<GateFog>()
        && let Some(mut layers) = world.get_mut::<RenderLayers>(entity)
    {
        *layers = if enabled {
            RenderLayers::DEFAULT
        } else {
            RenderLayers::NONE
        };
    }
}

pub(super) fn install(app: &mut App, camera: Entity) -> GameResult<()> {
    // Reserve resource entities before any fixed tick can spawn a pulse. The
    // host owns the tier until the player explicitly selects another preset.
    let world = app.world_mut()?;
    ResolvedRenderConfig::init_effects(world);
    world.init_resource::<ShadowConfig3d>();
    world.init_resource::<FramePacingConfig>();
    world.init_resource::<HostDynamicResolutionPolicy>();
    world.init_resource::<DesktopGpuHealth>();
    world.init_resource::<RenderMemoryPressure>();
    // The host resolves adapter defaults on startup and again after device loss.
    app.insert_resource(RenderConfigCustomizer(Arc::new(|facts, config| {
        customize(facts.contract, config);
    })))?;
    let mut last_policy = None;
    let mut last_effects = None;
    // Commit the frame's render policy after gameplay and HUD updates, before extraction.
    app.add_systems(PostUpdate, move |world: &mut World| {
        let Some(view) = world.get::<Camera>(camera) else {
            return;
        };
        let window = view.target.window_id(None).is_some();
        let multisampled = view.pbr().is_some_and(|pbr| pbr.msaa.count() > 1);
        let mut profile = ResolvedRenderConfig::for_world(world);
        if world
            .get_resource::<ButtonInput<KeyCode>>()
            .is_some_and(|keys| keys.just_pressed(KeyCode::F6))
        {
            let tiers = RenderQualityTier::ALL;
            profile.quality = tiers[(profile.quality as usize + 1) % tiers.len()];
            world.insert_resource(profile.quality);
            println!("Relay Vault render quality: {}", profile.quality);
        }
        let tier = profile.quality;
        if last_policy != Some((tier, window)) {
            apply_tier(world, tier, window);
            last_policy = Some((tier, window));
        }
        let pressure = pressure(world);
        let scale = scale_bps(world);
        let effects = profile.observe_effects(world, pressure, scale, multisampled);
        if last_effects == Some((tier, effects)) {
            return;
        }
        last_effects = Some((tier, effects));
        world.insert_resource(vault_shadows(tier, effects.shadow_scale_multiplier));
        if let Some(mut bloom) = world.get_mut::<BloomSettings>(camera) {
            bloom.enabled = effects.allow_bloom;
            bloom.intensity = super::BLOOM_INTENSITY * effects.bloom_intensity_scale;
        }
        if let Some(mut ssr) = world.get_mut::<SsrSettings>(camera) {
            ssr.enabled = effects.allow_ssr && tier >= RenderQualityTier::High;
        }
        if let Some(mut gtao) = world.get_mut::<GtaoSettings>(camera) {
            gtao.half_resolution = effects.gtao_half_resolution;
        }
        apply_fog(world, camera, tier, effects.allow_volumetrics);
    })?;
    Ok(())
}

#[test]
fn adapter_policy_only_restricts_defaults() {
    use nara::render_wgpu::{PlatformTier, RuntimeRenderProfile};
    let mut profile = RuntimeRenderProfile::for_tier(PlatformTier::Desktop).resolve();
    let original = profile;
    customize(GpuShaderContract::Native, &mut profile);
    assert_eq!(profile, original);
    customize(GpuShaderContract::Restricted, &mut profile);
    assert_eq!(profile.quality, RenderQualityTier::Low);
    assert!(!profile.memory.allow_ssr_with_msaa);
    customize(GpuShaderContract::Native, &mut profile);
    assert!(!profile.memory.allow_ssr_with_msaa);
    let mut balanced = RuntimeRenderProfile::for_tier(PlatformTier::WasmStandard).resolve();
    customize(GpuShaderContract::PortableWebGpu, &mut balanced);
    assert_eq!(balanced.quality, RenderQualityTier::Medium);
    assert!(balanced.allows_ssr(false) && !balanced.allows_ssr(true));
}

#[test]
fn fog_and_bloom_recover_from_platform_pressure_without_compounding() -> GameResult<()> {
    use std::time::Duration;
    let mut app = App::new();
    let world = app.world_mut()?;
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            BloomSettings::default(),
            VolumetricFog3d::default(),
        ))
        .id();
    let local = world.spawn(RenderLayers::DEFAULT).id();
    world.insert_resource(GateFog(local));
    world.insert_resource(PlatformServiceState {
        memory_pressure: PlatformPressure::Critical,
        ..Default::default()
    });
    install(&mut app, camera)?;
    app.update_with_delta(Duration::ZERO)?;
    assert!(!app.world().get::<BloomSettings>(camera).unwrap().enabled);
    assert_eq!(
        app.world().get::<RenderLayers>(local),
        Some(&RenderLayers::NONE)
    );
    app.insert_resource(PlatformServiceState::default())?;
    app.insert_resource(DesktopGpuHealth {
        drs_scale: Some(1.0),
        ..Default::default()
    })?;
    for _ in 0..4 * 180 {
        app.update_with_delta(Duration::ZERO)?;
    }
    let world = app.world();
    let bloom = world.get::<BloomSettings>(camera).unwrap();
    assert!(bloom.enabled && bloom.intensity == super::BLOOM_INTENSITY);
    assert_eq!(
        world.get::<RenderLayers>(local),
        Some(&RenderLayers::DEFAULT)
    );
    assert_eq!(world.resource::<ShadowConfig3d>().cascade_resolution, 1024);
    Ok(())
}
