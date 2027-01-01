use crate::shot::{
    Options, camera, diagnostic,
    wire::{CaptureDiagnostic, CaptureSeverity},
};
use nara_animation::{AnimationPlugin, PosePostProcessPlugin, TweenPlugin};
use nara_app::{App, CoreStage, FixedTime, RuntimeTimeSettings};
use nara_asset::{
    AssetProductRef, AssetSourcePath, Assets, NpakEntryKind, RuntimeAssetSource,
    cooked::NpakArchive, image::ImageAsset, load_asset_product_sync, model::Material3dAsset,
    set_runtime_asset_source, source::asset_product_path,
};
use nara_camera_rig::CameraRigPlugin;
use nara_dev_protocol::visual_verification::{Backend, CaptureSettings};
use nara_ecs::{Entity, IntoScheduleConfigs, World, bevy_ecs::query::With};
use nara_render_2d::{
    FlatViewPlugin,
    animation::SpriteAnimation2dProjectionPlugin,
    mesh2d::{Mesh2dPlugin, Mesh2dSourceHydrationPlugin},
    particles::ParticlePlugin,
    sprite::{SpritePropertyAnimationPlugin, SpriteSourceHydrationPlugin},
    sprite_render::SpriteRenderPlugin,
    tilemap::TilemapSourceHydrationPlugin,
};
use nara_render_3d::{ModelScene3d, Render3dCorePlugin};
use nara_render_core::gpu::{GpuDeviceRequirements, Renderer, wgpu};
use nara_render_core::{
    Extent2d, ExtractedViews, RenderImage2d, RenderImagePacket, RenderImageTargets, RenderPlugin,
    image::{ImagePlugin, ImagePreparePlugin},
};
use nara_render_host::offscreen::OffscreenRunner;
use nara_scene::{
    SceneAsset, SceneSpawnOptions, SceneSpawnOutcome,
    components::{ModelScene3dSource, ParticleEmitter3dSource, Trail3dSource},
    cooked::UnknownComponentPolicy,
    spatial::propagate_spatial,
    switch_scene_asset_sync_with_options,
};
use nara_sprite_anim::SpriteAnimationPlugin;
use nara_ui::UiPlugin;
use nara_vfx_3d::{GpuParticleEmitter3d, ParticleEmitter3d, Trail3d};
use nara_world_3d::World3dPlugin;
use std::{collections::BTreeSet, sync::Arc, time::Duration};

use super::{CaptureError, open_hashed_archive};
const MAX_SCENE_PARTICLES: u64 = 250_000;
const MAX_SCENE_TRAIL_POINTS: u64 = 100_000;

pub(in crate::shot) struct Preview {
    pub app: App,
    pub images: Vec<RenderImagePacket>,
    pub(super) bindings: Arc<[camera::CameraBinding]>,
    pub(in crate::shot) spawned: SceneSpawnOutcome,
    pub(super) default_light_applied: bool,
}

pub(in crate::shot) fn skipped_diagnostics(
    scene: AssetProductRef,
    spawned: &SceneSpawnOutcome,
    severity: CaptureSeverity,
) -> Vec<CaptureDiagnostic> {
    let mut diagnostics = Vec::new();
    for component in &spawned.skipped_components {
        let mut warning = diagnostic(
            "nara.shot.skipped_component",
            severity,
            &format!(
                "Skipped {} rows for unregistered component type {:016x} and any animation tracks targeting those rows.",
                component.row_count, component.type_hash
            ),
        );
        warning.asset_id = Some(scene.source_id().to_string());
        diagnostics.push(warning);
    }
    for (product, kind) in &spawned.skipped_dependencies {
        let mut warning = diagnostic(
            "nara.shot.skipped_dependency",
            severity,
            &format!("Skipped {kind:?} product {product} because no preview loader is installed."),
        );
        warning.asset_id = Some(product.source_id().to_string());
        diagnostics.push(warning);
    }
    diagnostics
}

/// Load the scene and its cameras for inspection without requesting a GPU adapter.
pub fn load_preview(options: &Options) -> Result<(App, SceneSpawnOutcome), CaptureError> {
    options.validate_request(None, None, false)?;
    let (archive, _) = open_hashed_archive(&options.archive)?;
    let scene = select_scene(&archive, options.scene.as_deref())?;
    let preview = prepare_preview(archive, scene, options.view_count(), options)?;
    Ok((preview.app, preview.spawned))
}

pub(in crate::shot) fn prepare_preview(
    archive: NpakArchive,
    scene: AssetProductRef,
    view_count: usize,
    options: &Options,
) -> Result<Preview, CaptureError> {
    let asset = SceneAsset::from_cooked(archive.read_product_kind(scene, NpakEntryKind::Scene)?)?;
    let extent =
        Extent2d::new(options.width, options.height).ok_or(CaptureError::IncompleteTarget)?;
    let images = (0..view_count)
        .map(|_| {
            Ok(RenderImagePacket::new(
                RenderImage2d::allocate_handle()?,
                extent,
            )?)
        })
        .collect::<Result<Vec<_>, CaptureError>>()?;
    let fixed_dt = options.fixed_dt();
    let mut app = preview_app(&images, fixed_dt)?;
    let world = app.world_mut()?;
    set_runtime_asset_source(
        world,
        RuntimeAssetSource::from_npak_archive(Arc::new(archive)),
    )?;
    let spawned = switch_scene_asset_sync_with_options(
        world,
        scene.source_id(),
        &asset,
        SceneSpawnOptions {
            transform: None,
            unknown_components: UnknownComponentPolicy::Skip,
            skip_unregistered_dependencies: true,
        },
    )
    .map_err(Box::new)?;
    // Unknown game logic may be omitted, but never silently drop capture inputs.
    for component in &spawned.skipped_components {
        check_skipped_camera_component(component.type_hash)?;
    }
    validate_scene_budget(world)?;
    prepare_models_and_textures(world)?;
    let bindings = bind_preview_cameras(&mut app, &images, options)?;

    for _ in 0..options.steps {
        app.update_with_delta(fixed_dt)?;
    }
    app.update_with_delta(Duration::ZERO)?;
    check_routes(&app)?;
    let fixed_steps = app.world().resource::<FixedTime>().tick();
    if fixed_steps != u64::from(options.steps) {
        return Err(CaptureError::FixedSteps {
            actual: fixed_steps,
            expected: options.steps,
        });
    }
    let extracted = app.world().resource::<ExtractedViews>().as_slice();
    for (index, binding) in bindings.iter().enumerate() {
        if !extracted.iter().any(|view| view.target == binding.target) {
            return Err(CaptureError::NoCamera(index + 1));
        }
    }
    let default_light_applied =
        options.default_light && camera::apply_default_light(app.world_mut()?, &bindings);
    if default_light_applied {
        app.update_with_delta(Duration::ZERO)?;
    }

    Ok(Preview {
        app,
        images,
        bindings,
        spawned,
        default_light_applied,
    })
}

pub fn backends(backend: Backend) -> Option<wgpu::Backends> {
    match backend {
        Backend::Auto => None,
        Backend::Dx12 => Some(wgpu::Backends::DX12),
        Backend::Vulkan => Some(wgpu::Backends::VULKAN),
        Backend::Metal => Some(wgpu::Backends::METAL),
        Backend::Gl => Some(wgpu::Backends::GL),
    }
}

pub(in crate::shot) fn preview_renderer(
    app: &mut App,
    backend: Backend,
) -> Result<Renderer, CaptureError> {
    let backends = backends(backend);
    let requirements = app.world().resource::<GpuDeviceRequirements>().clone();
    let gpu = OffscreenRunner::request_gpu(backends, Some(requirements))?;
    let mut renderer = Renderer::new(gpu);
    renderer.adopt_passes(app.world_mut()?)?;
    Ok(renderer)
}

pub(super) fn component_hash(id: &str) -> u64 {
    let mut hash = blake3::Hasher::new();
    hash.update(b"nara.nscn.component-id.v1\0");
    hash.update(id.as_bytes());
    u64::from_le_bytes(*hash.finalize().as_bytes().first_chunk().unwrap())
}
pub(super) fn check_skipped_camera_component(hash: u64) -> Result<(), CaptureError> {
    use nara_camera_rig::*;
    use nara_reflect::Schema;
    use nara_render_data::*;
    use nara_render_data_3d::*;
    use nara_scene::components::{CameraSource, Fog3dSource};
    for id in [
        CameraSource::COMPONENT_ID,
        CameraBrain::COMPONENT_ID,
        VirtualCamera::COMPONENT_ID,
        CameraFollow::COMPONENT_ID,
        CameraFraming::COMPONENT_ID,
        CameraShake::COMPONENT_ID,
        CameraConfiner::COMPONENT_ID,
        CameraLens::COMPONENT_ID,
        TelephotoRig::COMPONENT_ID,
        FlyCamera3d::COMPONENT_ID,
        OrbitCamera3d::COMPONENT_ID,
        SpringArm3d::COMPONENT_ID,
        AtmosphereVolume::COMPONENT_ID,
        AtmosphereSettings::COMPONENT_ID,
        ColorGradingSettings::COMPONENT_ID,
        BloomSettings::COMPONENT_ID,
        HdrSettings::COMPONENT_ID,
        VignetteSettings::COMPONENT_ID,
        ScreenFadeSettings::COMPONENT_ID,
        SharpenSettings::COMPONENT_ID,
        FxaaSettings::COMPONENT_ID,
        DepthOfFieldSettings::COMPONENT_ID,
        VolumetricGodrays3d::COMPONENT_ID,
        Fog3dSource::COMPONENT_ID,
        TaaSettings::COMPONENT_ID,
        TemporalUpscaler::COMPONENT_ID,
        MotionBlurSettings::COMPONENT_ID,
        SsrSettings::COMPONENT_ID,
        AutoExposure3d::COMPONENT_ID,
        OutlineSettings3d::COMPONENT_ID,
        GtaoSettings::COMPONENT_ID,
        SsilSettings::COMPONENT_ID,
        SscsSettings::COMPONENT_ID,
        MotionVectors3d::COMPONENT_ID,
        TemporalJitter3d::COMPONENT_ID,
        PainterlySettings3d::COMPONENT_ID,
        InkCreaseSettings3d::COMPONENT_ID,
        VolumetricFog3d::COMPONENT_ID,
        EnvironmentSettings3d::COMPONENT_ID,
        ProceduralSky::COMPONENT_ID,
        AtmosphericSky3d::COMPONENT_ID,
        VolumetricClouds3d::COMPONENT_ID,
        LodSettings3d::COMPONENT_ID,
    ] {
        if hash == component_hash(id) {
            return Err(CaptureError::InvalidCamera(format!(
                "missing capture component {id}"
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_scene_budget(world: &mut World) -> Result<(), CaptureError> {
    let add_particle_capacity = |total: u64, capacity| {
        let total = total.saturating_add(capacity);
        if total > MAX_SCENE_PARTICLES {
            return Err(CaptureError::SceneBudget(format!(
                "Scene particle capacity exceeds {MAX_SCENE_PARTICLES}"
            )));
        }
        Ok(total)
    };
    let mut particles = 0_u64;
    let mut emitters = world.query_filtered::<
        (Option<&ParticleEmitter3dSource>, Option<&ParticleEmitter3d>),
        nara_ecs::bevy_ecs::query::Or<(With<ParticleEmitter3dSource>, With<ParticleEmitter3d>)>,
    >();
    for (source, runtime) in emitters.iter(world) {
        let (limit, rate, lifetime) = if let Some(source) = source {
            (
                u64::from(source.max_particles),
                source.rate,
                source.lifetime,
            )
        } else if let Some(runtime) = runtime {
            let settings = &runtime.settings;
            (
                settings.max_particles as u64,
                settings.rate,
                settings.lifetime,
            )
        } else {
            continue;
        };
        if ![rate, lifetime]
            .into_iter()
            .all(|value| value.is_finite() && value >= 0.0)
        {
            return Err(CaptureError::SceneBudget(
                "Particle emission rate and lifetime must be finite and non-negative".into(),
            ));
        }
        particles = add_particle_capacity(particles, limit)?;
    }
    world
        .query::<&GpuParticleEmitter3d>()
        .iter(world)
        .map(|emitter| u64::from(emitter.capacity()))
        .try_fold(particles, add_particle_capacity)?;

    let mut points = 0_u64;
    let mut trails = world.query_filtered::<
        (Option<&Trail3dSource>, Option<&Trail3d>),
        nara_ecs::bevy_ecs::query::Or<(With<Trail3dSource>, With<Trail3d>)>,
    >();
    for (source, runtime) in trails.iter(world) {
        let limit = source.map_or_else(
            || runtime.map_or(0, |trail| trail.settings.max_points as u64),
            |source| u64::from(source.max_points),
        );
        points = points.saturating_add(limit);
        if points > MAX_SCENE_TRAIL_POINTS {
            return Err(CaptureError::SceneBudget(format!(
                "Scene trail capacity exceeds {MAX_SCENE_TRAIL_POINTS} points"
            )));
        }
    }
    Ok(())
}

fn prepare_models_and_textures(world: &mut World) -> Result<(), CaptureError> {
    let models: Vec<_> = world
        .query_filtered::<Entity, With<ModelScene3dSource>>()
        .iter(world)
        .collect();
    for entity in models {
        ModelScene3d::instantiate_authored(world, entity)?;
    }
    let materials = world.resource::<Assets<Material3dAsset>>();
    let textures: BTreeSet<_> = materials
        .iter()
        .flat_map(|(_, material)| material.image_dependencies())
        .collect();
    for texture in textures {
        load_asset_product_sync::<ImageAsset>(world, texture)?;
    }
    Ok(())
}

pub(in crate::shot) fn preview_app(
    images: &[RenderImagePacket],
    fixed_dt: Duration,
) -> Result<App, CaptureError> {
    let mut app = App::new();
    use nara_scene::spatial::{SpatialExtractSet, SpatialFixedSet, SpatialTaskSet};
    app.add_plugins((
        nara_reflect::ComponentRegistryPlugin,
        nara_app::diagnostics::DiagnosticsPlugin,
        nara_asset::AssetPlugin,
        nara_scene::SpatialPlugin,
        nara_scene::ScenePlugin,
        nara_render_data::RenderDataPlugin,
        nara_render_data_3d::RenderData3dPlugin,
        nara_input::InputPlugin,
    ))?
    .add_plugins((
        ImagePlugin,
        AnimationPlugin,
        TweenPlugin,
        SpriteAnimationPlugin,
        SpriteAnimation2dProjectionPlugin,
        ParticlePlugin,
        Mesh2dPlugin,
        Mesh2dSourceHydrationPlugin,
        SpriteSourceHydrationPlugin,
        TilemapSourceHydrationPlugin,
        SpritePropertyAnimationPlugin,
    ))?
    .add_plugins((
        RenderPlugin::default(),
        nara_post_process::PostProcessPlugin,
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))?
    .add_plugins((
        Render3dCorePlugin,
        nara_vfx_3d::Vfx3dSimulationPlugin,
        nara_vfx_3d::Vfx3dRenderPlugin,
        nara_post_process_3d::PostProcess3dPlugin,
        nara_gi_3d::Gi3dPlugin,
    ))?
    .add_plugins((
        CameraRigPlugin,
        PosePostProcessPlugin,
        World3dPlugin,
        UiPlugin,
    ))?
    .add_plugins((
        nara_sprite_3d::Sprite3dSimulationPlugin,
        nara_sprite_3d::Sprite3dRenderPlugin,
    ))?;
    // Keep asset publication, spatial propagation and the two view pipelines ordered.
    app.configure_sets(
        CoreStage::TaskUpdate,
        SpatialTaskSet::Partition.after(nara_asset::AssetLoadSet::Refresh),
    )?
    .configure_sets(
        CoreStage::FixedUpdate,
        nara_scene::ResolveTilemapAssets.in_set(SpatialFixedSet::ResolveTilemapAssets),
    )?
    .configure_sets(
        CoreStage::Extract,
        (
            nara_render_2d::FlatViewSet::PrepareOverrides.in_set(SpatialExtractSet::FlatViews),
            nara_render_core::view::RenderExtractSet::Views
                .in_set(SpatialExtractSet::MergeViews)
                .after(SpatialExtractSet::FlatViews),
            nara_render_data::AtmosphereSet::Pbr.before(nara_ui::UiExtractSet::SyncOverlays),
        ),
    )?;
    app.insert_resource(FixedTime::new(fixed_dt)?)?
        .insert_resource(RuntimeTimeSettings::default().with_max_delta(Duration::from_secs(1))?)?;
    let mut targets = app.world_mut()?.resource_mut::<RenderImageTargets>();
    for &image in images {
        targets.insert(image);
    }
    Ok(app)
}

#[derive(nara_ecs::Resource)]
struct RoutingFailure(String);
pub(super) fn check_routes(app: &App) -> Result<(), CaptureError> {
    match app.world().get_resource::<RoutingFailure>() {
        Some(error) => Err(CaptureError::InvalidCamera(error.0.clone())),
        None => Ok(()),
    }
}
pub(super) fn bind_preview_cameras(
    app: &mut App,
    images: &[RenderImagePacket],
    settings: &CaptureSettings,
) -> Result<Arc<[camera::CameraBinding]>, CaptureError> {
    let bindings: Arc<[_]> = camera::bind(app.world_mut()?, images, settings)
        .map_err(CaptureError::InvalidCamera)?
        .into();
    let camera_routes = Arc::clone(&bindings);
    app.add_systems(CoreStage::First, camera::restore)?;
    app.add_systems(
        CoreStage::Extract,
        (move |world: &mut World| {
            if let Err(error) = camera::route(world, &camera_routes) {
                world.insert_resource(RoutingFailure(error));
            }
        })
        .after(propagate_spatial)
        .after(nara_scene::spatial::SpatialExtractSet::PrepareCamera)
        .before(nara_render_core::CameraCanvasSet::Collect),
    )?;
    Ok(bindings)
}

pub(in crate::shot) fn select_scene(
    archive: &NpakArchive,
    selector: Option<&str>,
) -> Result<AssetProductRef, CaptureError> {
    let mut scenes = archive
        .entries()
        .iter()
        .filter(|entry| entry.kind == NpakEntryKind::Scene);
    let selected = match selector {
        None => scenes
            .clone()
            .next()
            .filter(|_| scenes.clone().nth(1).is_none()),
        Some(selector) => {
            let id = selector
                .parse()
                .ok()
                .or_else(|| archive.resolve_path(&AssetSourcePath::new(selector).ok()?));
            scenes.clone().find(|entry| {
                entry.reference().is_primary() && Some(entry.id) == id
                    || asset_product_path(entry.reference()).as_str() == selector
            })
        }
    };
    if let Some(entry) = selected {
        return Ok(entry.reference());
    }
    let reason = selector.map_or_else(
        || "Specify --scene when the archive does not contain exactly one scene".into(),
        |selector| format!("No scene matches {selector:?} in the archive"),
    );
    let mut ids = scenes
        .by_ref()
        .take(32)
        .map(|entry| asset_product_path(entry.reference()).to_string())
        .collect::<Vec<_>>();
    if scenes.next().is_some() {
        ids.push("…".into());
    }
    Err(CaptureError::SceneSelection(
        reason,
        if ids.is_empty() {
            "none".into()
        } else {
            ids.join(", ")
        },
    ))
}
