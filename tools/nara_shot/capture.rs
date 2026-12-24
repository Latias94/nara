use std::{
    collections::BTreeSet,
    io::{self, Seek},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    aov::{self, CapturePass},
    args::Options,
    camera, diagnostic,
    evidence::{SubmittedView, ViewWriter},
    gi,
    pixels::{self, PixelError},
    readback,
    scene_meshes::{MaterialProbePass, SceneMeshes},
    wire::{
        CaptureAdapter, CaptureCameraPose, CaptureDiagnostic, CaptureEvidence, CaptureFrameMetrics,
        CaptureReport, CaptureSeverity, CaptureSkippedComponent,
    },
};
use nara::{
    MinimalPlugins,
    animation::PosePostProcessPlugin,
    animation::{AnimationPlugin, TweenPlugin},
    app::{
        AddPluginsError, App, AppRunError, CoreStage, FixedTime, PluginError, RuntimeTimeSettings,
        TimeSettingsError,
    },
    asset::{
        AssetError, AssetLoadError, AssetProductRef, AssetSourcePath, Assets, NpakEntryKind,
        RuntimeAssetSource,
        cooked::{NpakArchive, NpakError},
        image::ImageAsset,
        load_asset_product_sync,
        model::Material3dAsset,
        set_runtime_asset_source,
        source::asset_product_path,
    },
    camera_rig::CameraRigPlugin,
    ecs::{Entity, IntoScheduleConfigs, World, bevy_ecs::query::With},
    render_core::{
        Extent2d, ExtractedViews, RenderFramePacketError, RenderFrameSourceGeneration,
        RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderImageTargets, RenderPlugin,
        ViewPipelineId,
        image::{ImagePlugin, ImagePreparePlugin},
    },
    render_wgpu::{
        GpuDeviceRequirements, OffscreenFrame, OffscreenRunner, PostProcessStage,
        RenderFrameOutput, Renderer, WgpuRenderError, wgpu,
    },
    render2d::{
        FlatViewPlugin,
        animation::{SpriteAnimation2dProjectionPlugin, SpriteAnimationPlugin},
        mesh2d::{Mesh2dPlugin, Mesh2dSourceHydrationPlugin},
        particles::ParticlePlugin,
        sprite::{SpritePropertyAnimationPlugin, SpriteSourceHydrationPlugin},
        sprite_render::SpriteRenderPlugin,
        tilemap::TilemapSourceHydrationPlugin,
    },
    render3d::{ModelScene3d, ModelSceneError, Render3dPlugin},
    scene::{
        SceneAsset, SceneError, SceneSpawnOptions, SceneSpawnOutcome,
        components::{ModelScene3dSource, ParticleEmitter3dSource, Trail3dSource},
        cooked::{CookedSceneError, UnknownComponentPolicy},
        spatial::propagate_spatial,
        switch_scene_asset_sync_with_options,
    },
    ui::UiPlugin,
    vfx3d::{GpuParticleEmitter3d, ParticleEmitter3d, Trail3d},
    world3d::World3dPlugin,
};
use nara_dev_protocol::visual_verification::{
    Aov, Backend, CaptureSettings, VisualProbe, open_regular,
};

const MAX_SCENE_PARTICLES: u64 = 250_000;
const MAX_SCENE_TRAIL_POINTS: u64 = 100_000;

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("could not read archive: {0}")]
    ArchiveIo(#[from] io::Error),
    #[error(transparent)]
    Archive(#[from] NpakError),
    #[error("{0}. Available scene IDs: {1}")]
    SceneSelection(String, String),
    #[error("view {0} has no active camera. Select a visible camera or provide a camera override")]
    NoCamera(usize),
    #[error("{0}")]
    InvalidCamera(String),
    #[error(transparent)]
    Reference(PixelError),
    #[error("strict PNG validation failed: {0}")]
    Strict(PixelError),
    #[error("view {0} has no visible content: {1}")]
    EmptyView(usize, PixelError),
    #[error("could not publish output PNG: {0}")]
    Output(PixelError),
    #[error(transparent)]
    ScenePayload(#[from] CookedSceneError),
    #[error(transparent)]
    Scene(#[from] Box<SceneError>),
    #[error(transparent)]
    Model(#[from] ModelSceneError),
    #[error(transparent)]
    Assets(#[from] AssetLoadError),
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error(transparent)]
    Plugin(#[from] PluginError),
    #[error(transparent)]
    PluginSetup(#[from] AddPluginsError),
    #[error(transparent)]
    App(#[from] AppRunError),
    #[error(transparent)]
    Time(#[from] TimeSettingsError),
    #[error(transparent)]
    Frame(#[from] RenderFramePacketError),
    #[error(transparent)]
    Gpu(#[from] WgpuRenderError),
    #[error("an offscreen frame requires valid dimensions and a frame source")]
    IncompleteTarget,
    #[error("GPU capture did not return its offscreen image")]
    MissingOutput,
    #[error("the preview scene ran {actual} fixed steps, expected {expected}")]
    FixedSteps { actual: u64, expected: u32 },
    #[error("{0}")]
    SceneBudget(String),
}

impl CaptureError {
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::ArchiveIo(_) | Self::Gpu(_) | Self::MissingOutput => 3,
            _ => 1,
        }
    }

    pub const fn code(&self) -> &'static str {
        match self {
            Self::SceneSelection(..) => "nara.shot.scene_selection",
            Self::NoCamera(_) => "nara.shot.no_camera",
            Self::InvalidCamera(_) => "nara.shot.invalid_camera",
            Self::Reference(_) => "nara.shot.invalid_reference",
            Self::EmptyView(..) => "nara.shot.empty_view",
            Self::Strict(_) => "nara.shot.strict_png_failed",
            Self::Output(_) => "nara.shot.output_failed",
            Self::Archive(_) | Self::ArchiveIo(_) => "nara.shot.invalid_archive",
            Self::SceneBudget(_) => "nara.shot.scene_budget_exceeded",
            Self::Scene(_) | Self::ScenePayload(_) | Self::Assets(_) | Self::Model(_) => {
                "nara.shot.scene_load_failed"
            }
            Self::Gpu(_) | Self::MissingOutput => "nara.shot.gpu_failed",
            _ => "nara.shot.capture_failed",
        }
    }
}

pub(super) fn open_hashed_archive(path: &Path) -> Result<(NpakArchive, String), CaptureError> {
    let mut file = open_regular(path)?;
    let archive = NpakArchive::from_file(file.try_clone()?)?;
    file.rewind()?;
    let hash = blake3::Hasher::new().update_reader(file)?.finalize();
    Ok((archive, hash.to_hex().to_string()))
}

pub(super) fn adapter_info(renderer: &Renderer) -> CaptureAdapter {
    let adapter = renderer.context().adapter().get_info();
    CaptureAdapter {
        name: adapter.name,
        backend: adapter.backend.to_str().into(),
        device_type: format!("{:?}", adapter.device_type),
        vendor_id: adapter.vendor,
        device_id: adapter.device,
        driver: adapter.driver,
        driver_info: adapter.driver_info,
    }
}

pub fn run(options: &Options, out: &Path) -> Result<CaptureReport, CaptureError> {
    run_with_setup(options, out, |_| {})
}

pub(crate) fn run_with_setup(
    options: &Options,
    out: &Path,
    configure_app: impl FnOnce(&mut App),
) -> Result<CaptureReport, CaptureError> {
    let archive_path = options.archive.as_path();
    let protected: Vec<_> = std::iter::once(archive_path)
        .chain(options.compare.as_deref())
        .collect();
    let outputs = options
        .output_plan(out, &protected)
        .map_err(|error| CaptureError::Output(error.into()))?;
    let (archive, archive_blake3) = open_hashed_archive(archive_path)?;
    let scene = select_scene(&archive, options.scene.as_deref())?;
    let reference = options
        .compare
        .as_deref()
        .map(|path| pixels::read_reference(path, options.width, options.height))
        .transpose()
        .map_err(CaptureError::Reference)?;

    let Preview {
        mut app,
        images,
        bindings,
        spawned,
        default_light_applied,
    } = prepare_preview(archive, scene, outputs.views.len(), options)?;
    configure_app(&mut app);
    let fixed_steps = app.world().resource::<FixedTime>().tick();
    let mut renderer = preview_renderer(&mut app, options.backend)?;
    let adapter = adapter_info(&renderer);
    let CapturedFrames {
        mut last,
        shots,
        metrics,
        meshes,
    } = render_frames(&mut app, &mut renderer, &images, options)?;

    let mut diagnostics = skipped_diagnostics(scene, &spawned, CaptureSeverity::Warning);
    let skipped_components = spawned
        .skipped_components
        .iter()
        .map(|component| CaptureSkippedComponent {
            type_hash: format!("{:016x}", component.type_hash),
            row_count: component.row_count,
        })
        .collect();

    let som_mapping = renderer
        .passes_mut()
        .post_process_mut::<CapturePass>(aov::PASS)
        .map(CapturePass::take_mapping)
        .unwrap_or_default();
    if let Some(pass) = renderer
        .passes_mut()
        .view_pass_mut::<MaterialProbePass>(ViewPipelineId::RENDER_3D)
    {
        pass.finish();
    }
    let mut writer = ViewWriter {
        batch: options.strict.then(pixels::PngBatch::default),
        options,
        protected: &protected,
        reference: reference.as_ref(),
        world: app.world(),
        meshes: meshes.as_deref(),
        som_mapping: &som_mapping,
        diagnostics: &mut diagnostics,
    };
    let mut views = Vec::with_capacity(images.len());
    for (index, ((image, binding), paths)) in images
        .iter()
        .zip(bindings.iter())
        .zip(&outputs.views)
        .enumerate()
    {
        let target = RenderFrameTarget::Image(*image);
        let packet = last
            .report
            .presented_packet(target)
            .ok_or(CaptureError::MissingOutput)?;
        let slot = last
            .images
            .iter()
            .position(|(candidate, _)| candidate == image)
            .ok_or(CaptureError::MissingOutput)?;
        let (_, image) = last.images.swap_remove(slot);
        views.push(writer.write(
            index,
            paths,
            &mut renderer,
            SubmittedView {
                packet,
                shots: &shots,
                binding,
                image: &image,
                draw_calls: last.report.draw_calls(target) as u64,
            },
        )?);
    }
    writer.finish()?;
    let light_atlas = views
        .iter()
        .any(|view| matches!(view.image.camera.pose, CaptureCameraPose::ThreeD { .. }))
        .then(|| gi::light_atlas(&mut renderer, options, app.world(), &mut diagnostics))
        .flatten();
    if options.require_gi
        && nara_project::capture_evidence::has_gi_degradation(&views, light_atlas.as_ref())
        && diagnostics
            .iter()
            .all(|entry| entry.severity != CaptureSeverity::Error)
    {
        diagnostics.push(diagnostic(
            "nara.shot.gi_degraded",
            CaptureSeverity::Error,
            "The submitted capture reports degraded global illumination.",
        ));
    }
    let primary = views
        .first()
        .ok_or(CaptureError::MissingOutput)?
        .image
        .clone();
    let ok = diagnostics
        .iter()
        .all(|entry| entry.severity != CaptureSeverity::Error);
    Ok(CaptureReport {
        schema_version: 1,
        ok,
        diagnostics,
        evidence: Some(CaptureEvidence {
            scene_id: scene.source_id(),
            scene_path: asset_product_path(scene).to_string(),
            archive_blake3,
            width: options.width,
            height: options.height,
            steps: fixed_steps,
            frames: options.frames,
            fixed_dt_ns: options.fixed_dt_ns(),
            color_conversion: options.conversion.name().into(),
            default_light_applied,
            adapter,
            skipped_components,
            frame_metrics: metrics,
            primary,
            som_mapping,
            views,
            light_atlas,
        }),
    })
}

pub(super) struct Preview {
    pub app: App,
    pub images: Vec<RenderImagePacket>,
    bindings: Arc<[camera::CameraBinding]>,
    pub(super) spawned: SceneSpawnOutcome,
    default_light_applied: bool,
}

pub(super) fn skipped_diagnostics(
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

pub(super) fn prepare_preview(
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

pub(super) fn backends(backend: Backend) -> Option<wgpu::Backends> {
    match backend {
        Backend::Auto => None,
        Backend::Dx12 => Some(wgpu::Backends::DX12),
        Backend::Vulkan => Some(wgpu::Backends::VULKAN),
        Backend::Metal => Some(wgpu::Backends::METAL),
        Backend::Gl => Some(wgpu::Backends::GL),
    }
}

pub(super) fn preview_renderer(app: &mut App, backend: Backend) -> Result<Renderer, CaptureError> {
    let backends = backends(backend);
    let requirements = app.world().resource::<GpuDeviceRequirements>().clone();
    let gpu = OffscreenRunner::request_gpu(backends, Some(requirements))?;
    let mut renderer = Renderer::new(gpu);
    #[cfg(test)]
    {
        let info = adapter_info(&renderer);
        eprintln!("Capture adapter {} ({})", info.name, info.backend);
        if let Ok(backend) = std::env::var("WGPU_BACKEND")
            && matches!(backend.as_str(), "vulkan" | "dx12")
        {
            assert_eq!(info.backend, backend);
        }
    }
    renderer.adopt_passes(app.world_mut()?)?;
    Ok(renderer)
}

struct CapturedFrames {
    last: RenderFrameOutput,
    shots: std::collections::HashMap<nara::render_core::RenderViewId, camera::PbrShot>,
    metrics: Vec<CaptureFrameMetrics>,
    meshes: Option<Arc<SceneMeshes>>,
}

fn render_frames(
    app: &mut App,
    renderer: &mut Renderer,
    images: &[RenderImagePacket],
    options: &Options,
) -> Result<CapturedFrames, CaptureError> {
    let generation =
        RenderFrameSourceGeneration::try_acquire().ok_or(CaptureError::IncompleteTarget)?;
    let mut metrics = Vec::with_capacity(options.frames as usize);
    let collect_meshes = options.aovs.contains(&Aov::EntityId)
        || options.probes.contains(&VisualProbe::MissingMat)
        || options.probes.contains(&VisualProbe::Zfight);
    if options.probes.contains(&VisualProbe::MissingMat) {
        MaterialProbePass::install(renderer)?;
    }
    for index in 1..=options.frames {
        if index > 1 {
            app.update_with_delta(Duration::ZERO)?;
        }
        check_routes(app)?;
        let final_frame = index == options.frames;
        let meshes = if final_frame && collect_meshes {
            Some(Arc::new(SceneMeshes::freeze(app.world_mut()?)))
        } else {
            None
        };
        if let Some(meshes) = &meshes
            && let Some(pass) = renderer
                .passes_mut()
                .view_pass_mut::<MaterialProbePass>(ViewPipelineId::RENDER_3D)
        {
            pass.enable_recording(Arc::clone(meshes));
        }
        if final_frame && let Some(pass) = CapturePass::new(options, meshes.clone()) {
            renderer
                .passes_mut()
                .register_post_process(aov::PASS, PostProcessStage::BeforeToneMapping, pass)
                .map_err(WgpuRenderError::from)?;
        }
        let world = app.world_mut()?;
        let views = world.resource::<ExtractedViews>();
        let frame = OffscreenFrame::capture(views, u64::from(index), generation)?;
        let mut shots = std::collections::HashMap::new();
        if final_frame {
            for view in views.as_slice() {
                if let Some(shot) = camera::PbrShot::freeze(world, view) {
                    shots.insert(view.id, shot);
                }
            }
        }
        let start = Instant::now();
        let output = frame.submit(renderer, world)?;
        readback::poll_gpu(
            renderer.context(),
            Some(output.report.submission.clone()),
            readback::GPU_TIMEOUT,
        )?;
        let render_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        renderer.check_errors()?;

        let mut metric = CaptureFrameMetrics {
            frame_index: u64::from(index),
            render_ns,
            draw_calls: 0,
            view_draw_calls: Vec::with_capacity(images.len()),
            world_instances: 0,
            graph_passes: 0,
        };
        for (view_index, &image) in images.iter().enumerate() {
            let target = RenderFrameTarget::Image(image);
            let packet = output
                .report
                .presented_packet(target)
                .ok_or(CaptureError::MissingOutput)?;
            if packet.views().is_empty() {
                return Err(CaptureError::NoCamera(view_index + 1));
            }
            if final_frame {
                pixels::validate_content(
                    output.report.world_instances(target),
                    output.report.ui_draws(target),
                )
                .map_err(|error| CaptureError::EmptyView(view_index + 1, error))?;
            }
            metric.frame_index = packet.frame_index();
            let draw_calls = output.report.draw_calls(target) as u64;
            metric.view_draw_calls.push(draw_calls);
            metric.draw_calls += draw_calls;
            metric.world_instances += output.report.world_instances(target) as u64;
            metric.graph_passes += output.report.pass_count(target) as u64;
        }
        metrics.push(metric);
        if final_frame {
            return Ok(CapturedFrames {
                last: output,
                shots,
                metrics,
                meshes,
            });
        }
    }
    Err(CaptureError::MissingOutput)
}

fn component_hash(id: &str) -> u64 {
    let mut hash = blake3::Hasher::new();
    hash.update(b"nara.nscn.component-id.v1\0");
    hash.update(id.as_bytes());
    u64::from_le_bytes(*hash.finalize().as_bytes().first_chunk().unwrap())
}
fn check_skipped_camera_component(hash: u64) -> Result<(), CaptureError> {
    use nara::{
        camera_rig::*,
        prelude::Schema,
        render_data::*,
        scene::components::{CameraSource, Fog3dSource},
    };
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

fn validate_scene_budget(world: &mut World) -> Result<(), CaptureError> {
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
        nara::ecs::bevy_ecs::query::Or<(With<ParticleEmitter3dSource>, With<ParticleEmitter3d>)>,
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
        nara::ecs::bevy_ecs::query::Or<(With<Trail3dSource>, With<Trail3d>)>,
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
        .flat_map(|(_, material)| material.dependencies().map(|(image, _)| image))
        .collect();
    for texture in textures {
        load_asset_product_sync::<ImageAsset>(world, texture)?;
    }
    Ok(())
}

fn preview_app(images: &[RenderImagePacket], fixed_dt: Duration) -> Result<App, CaptureError> {
    let mut app = App::new();
    // MinimalPlugins supplies the input and spatial plugins required by CameraRigPlugin.
    app.add_plugins(MinimalPlugins)?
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
            nara::post_process::PostProcessPlugin,
            FlatViewPlugin,
            ImagePreparePlugin,
            SpriteRenderPlugin,
            Render3dPlugin,
            CameraRigPlugin,
            PosePostProcessPlugin,
            World3dPlugin,
            UiPlugin,
            nara::AtmosphereUiSchedulePlugin,
        ))?
        .add_plugins((
            nara::sprite_3d::Sprite3dSimulationPlugin,
            nara::sprite_3d::Sprite3dRenderPlugin,
        ))?;
    app.insert_resource(FixedTime::new(fixed_dt)?)?
        .insert_resource(RuntimeTimeSettings::default().with_max_delta(Duration::from_secs(1))?)?;
    let mut targets = app.world_mut()?.resource_mut::<RenderImageTargets>();
    for &image in images {
        targets.insert(image);
    }
    Ok(app)
}

#[derive(nara::ecs::Resource)]
struct RoutingFailure(String);
fn check_routes(app: &App) -> Result<(), CaptureError> {
    match app.world().get_resource::<RoutingFailure>() {
        Some(error) => Err(CaptureError::InvalidCamera(error.0.clone())),
        None => Ok(()),
    }
}
fn bind_preview_cameras(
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
        .after(nara::scene::spatial::SpatialExtractSet::PrepareCamera)
        .before(nara::render_core::CameraCanvasSet::Collect),
    )?;
    Ok(bindings)
}

pub(super) fn select_scene(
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

#[cfg(test)]
mod tests {
    use super::*;
    use nara::{
        animation::{BoneSocket, BoneSocketTarget},
        app::Plugin,
        camera_rig::{CameraBrain, VirtualCamera},
        core::{Quat, Vec3},
        render3d::Gi3dPlugin,
        scene::{
            Name,
            components::CameraSource,
            spatial::{GlobalTransform, Transform},
        },
    };
    use nara_dev_protocol::visual_verification::CameraTarget;

    #[test]
    fn missing_camera_registration_is_fatal_but_unknown_game_data_can_skip() {
        for id in [
            "nara.Fog3dSource",
            "nara.MotionBlurSettings",
            "nara.SsrSettings",
            "nara.AutoExposure3d",
            "nara.OutlineSettings3d",
        ] {
            assert!(
                matches!(check_skipped_camera_component(component_hash(id)),Err(CaptureError::InvalidCamera(message)) if message.contains(id))
            );
        }
        check_skipped_camera_component(component_hash("game.Health")).unwrap();

        // Deliberately omit all registrations and inspect the actual skipped wire column.
        use nara::{
            reflect::ComponentSchemaCatalog,
            scene::{
                authoring::{SceneDocument, SceneEntity},
                components::Fog3dSource,
                cook::cook_flattened_scene,
                cooked::{CookedRegistry, CookedScene},
            },
        };
        let mut scene = SceneDocument::new("0193f300-657f-7000-8000-000000000001".parse().unwrap());
        let mut camera = SceneEntity::new(
            "0193f300-657f-7000-8000-000000000002".parse().unwrap(),
            "Fog",
        );
        camera.set(&Fog3dSource::default()).unwrap();
        scene.entities.push(camera);
        let catalog = ComponentSchemaCatalog::from_components(
            nara::render_data::builtin_render_data_schemas().unwrap(),
        )
        .unwrap();
        let cooked = cook_flattened_scene(&scene, &catalog).unwrap();
        let parsed = CookedScene::parse(&cooked.bytes).unwrap();
        let prepared = parsed
            .prepare_with_policy(&CookedRegistry::new(), UnknownComponentPolicy::Skip)
            .unwrap();
        // Cooking can add required spatial columns alongside fog.
        let missing = prepared
            .skipped_components()
            .iter()
            .find(|column| column.type_hash == component_hash("nara.Fog3dSource"))
            .expect("expected the unregistered fog column");
        assert_eq!(missing.row_count, 1);
        assert!(matches!(
            check_skipped_camera_component(missing.type_hash),
            Err(CaptureError::InvalidCamera(_))
        ));
    }
    #[test]
    fn preview_app_installs_world_3d_and_gi_without_plugin_conflicts() {
        let mut app = preview_app(&[], Duration::from_millis(16)).unwrap();
        use nara::ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};
        app.set_schedule_build_settings(
            CoreStage::Extract,
            ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            },
        )
        .unwrap();
        let report = app.inspect_schedule(CoreStage::Extract).unwrap();
        assert!(report.ambiguities.is_empty(), "{:?}", report.ambiguities);
        assert!(app.has_plugin(nara::world3d::WORLD_3D_SIMULATION_PLUGIN_ID));
        assert!(app.has_plugin(nara::world3d::WORLD_3D_RENDER_PLUGIN_ID));
        assert!(app.has_plugin(Gi3dPlugin::declaration().id));
        assert!(app.has_plugin(nara::sprite_3d::SPRITE_3D_SIMULATION_PLUGIN_ID));
        assert!(app.has_plugin(nara::sprite_3d::SPRITE_3D_RENDER_PLUGIN_ID));
        assert!(
            app.world()
                .contains_resource::<nara::render_data::Sprite3dPickSnapshot>()
        );
        assert!(
            app.world()
                .resource::<nara::asset::AssetServer>()
                .loader_registry()
                .contains::<nara::asset::Heightfield3dAsset>()
        );
        app.update_with_delta(Duration::ZERO).unwrap();
    }

    #[test]
    fn flat_metadata_preserves_parent_shear_and_virtual_lens() {
        use nara::{
            render_data::{Camera, CameraProjection},
            scene::spatial::ChildOf,
        };
        let settings = CaptureSettings::default();
        let extent = Extent2d::new(settings.width, settings.height).unwrap();
        let images =
            [RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap()];
        let mut app = preview_app(&images, Duration::from_millis(16)).unwrap();
        let world = app.world_mut().unwrap();
        let parent = world
            .spawn(Transform {
                scale: Vec3::new(1., 2., 1.),
                ..Default::default()
            })
            .id();
        let projection = CameraProjection::Orthographic {
            height: 100.,
            zoom: 1.,
            near: 0.1,
            far: 1000.,
        };
        let physical = world
            .spawn((
                Camera {
                    projection,
                    ..Camera::flat_2d()
                },
                ChildOf(parent),
                Transform::from_xyz(1., 2., 0.).with_rotation(Quat::from_rotation_z(0.5)),
            ))
            .id();
        bind_preview_cameras(&mut app, &images, &settings).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        let (origin, x, y, _) = world
            .get::<GlobalTransform>(physical)
            .unwrap()
            .affine_2d_axes();
        assert!(x.dot(y).abs() > 0.1);
        let view = world.resource::<ExtractedViews>().as_slice()[0];
        let (pose, height, zoom) = view.mapping_2d().unwrap().camera();
        assert_eq!((height, zoom), (100., 1.));
        assert_eq!(
            pose,
            nara::core::Mat3::from_cols(x.extend(0.), y.extend(0.), origin.extend(1.))
        );
        world.entity_mut(physical).insert(CameraBrain::default());
        world.spawn(VirtualCamera {
            height: Some(80.),
            zoom: Some(4.),
            ..Default::default()
        });
        app.update_with_delta(Duration::ZERO).unwrap();
        let view = app.world().resource::<ExtractedViews>().as_slice()[0];
        let (_, height, zoom) = view.mapping_2d().unwrap().camera();
        assert_eq!((height, zoom), (20., 4.));
    }
    #[test]
    fn capture_build_isolates_unselected_viewports_and_canvas_requests() {
        use nara::{
            core::Vec2,
            render_core::{PixelArtPreset2d, ViewportRect},
            render_data::{Camera, CameraPipeline},
        };
        use nara_dev_protocol::visual_verification::CameraOverride;
        for camera in [
            None,
            Some(CameraOverride::TwoD {
                center: Vec2::ZERO,
                zoom: 2.,
            }),
            Some(CameraOverride::ThreeD {
                eye: Vec3::Z,
                target: Vec3::ZERO,
                fov_deg: 60.,
            }),
        ] {
            let mut settings = CaptureSettings::default();
            settings.camera = camera;
            settings.width = 320;
            settings.height = 180;
            let extent = Extent2d::new(settings.width, settings.height).unwrap();
            let images =
                [
                    RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
                        .unwrap(),
                ];
            let mut app = preview_app(&images, Duration::from_millis(16)).unwrap();
            for order in 0..3 {
                let mut cam = Camera::flat_2d();
                cam.order = order;
                cam.viewport = ViewportRect::new(0, 0, 64, 64);
                if let CameraPipeline::Flat2d(config) = &mut cam.pipeline {
                    config.pixel_art =
                        Some(PixelArtPreset2d::default().with_nearest_sampling(order == 1));
                }
                app.world_mut().unwrap().spawn(cam);
            }
            bind_preview_cameras(&mut app, &images, &settings).unwrap();
            for index in 1..=2 {
                app.update_with_delta(Duration::ZERO).unwrap();
                check_routes(&app).unwrap();
                let views = app.world().resource::<ExtractedViews>();
                assert_eq!(views.len(), 1);
                OffscreenFrame::capture(
                    views,
                    index,
                    RenderFrameSourceGeneration::try_acquire().unwrap(),
                )
                .unwrap();
            }
        }
    }

    #[test]
    fn preview_extracts_virtual_camera_pose_from_bone_socket() {
        let mut settings = CaptureSettings::default();
        settings.cameras.push(CameraTarget::Name("Capture".into()));
        let extent = Extent2d::new(settings.width, settings.height).unwrap();
        let images =
            [RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap()];
        let mut app = preview_app(&images, Duration::from_millis(16)).unwrap();
        let world = app.world_mut().unwrap();
        let physical_eye = Vec3::new(0.0, 0.0, 10.0);
        let physical_camera = world
            .spawn((
                Name("Capture".into()),
                CameraSource {
                    enabled: false,
                    ..CameraSource::pbr_3d()
                },
                CameraBrain::default(),
                Transform::from_translation(physical_eye),
            ))
            .id();
        let bone = world
            .spawn(
                Transform::from_translation(Vec3::new(3.0, 2.0, 1.0))
                    .with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2)),
            )
            .id();
        let shot = world
            .spawn((
                VirtualCamera {
                    projection: Some(nara::render3d::CameraProjection::Orthographic {
                        height: 6.,
                        zoom: 2.,
                        near: 0.25,
                        far: 50.,
                    }),
                    ..VirtualCamera::pbr_3d()
                },
                BoneSocket {
                    local_offset: Transform::from_translation(2.0 * Vec3::X),
                    ..BoneSocket::new(BoneSocketTarget::Entity(bone.into()))
                },
            ))
            .id();

        let bindings = bind_preview_cameras(&mut app, &images, &settings).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();

        let world = app.world();
        let expected_eye = Vec3::new(3.0, 2.0, -1.0);
        let socket_pose = world.get::<GlobalTransform>(shot).unwrap();
        assert!(socket_pose.translation().abs_diff_eq(expected_eye, 1e-5));
        assert!(
            world
                .get::<GlobalTransform>(physical_camera)
                .unwrap()
                .translation()
                .abs_diff_eq(physical_eye, 1e-5)
        );
        let presentation = world.resource::<nara::render_data::CameraPresentationPoses>();
        assert!(
            Vec3::from(presentation.get(physical_camera).unwrap().translation)
                .abs_diff_eq(expected_eye, 1e-5)
        );
        let view = world
            .resource::<ExtractedViews>()
            .as_slice()
            .iter()
            .find(|view| view.target == bindings[0].target)
            .unwrap();
        assert_eq!(view.camera_entity, physical_camera);
        let view = *view;
        let frozen = camera::PbrShot::freeze(world, &view).unwrap();
        app.world_mut()
            .unwrap()
            .entity_mut(physical_camera)
            .remove::<nara::render3d::Camera>();
        let CaptureCameraPose::ThreeD {
            eye,
            forward,
            projection,
            ..
        } = camera::describe(app.world(), &view, Some(&frozen), bindings[0].override_pose)
            .unwrap()
            .pose
        else {
            panic!("expected a 3D capture view");
        };
        assert!(matches!(
            projection,
            crate::wire::CaptureProjection::Orthographic {
                viewport_height: 3.,
                near: 0.25,
                far: 50.
            }
        ));
        assert!(Vec3::from_array(eye).abs_diff_eq(expected_eye, 1e-5));
        assert!(Vec3::from_array(forward).abs_diff_eq(Vec3::NEG_X, 1e-5));
    }

    #[test]
    fn scene_budget_counts_all_emitters_and_trails_before_hydration() {
        let mut world = World::new();
        for _ in 0..61 {
            world.spawn(ParticleEmitter3dSource {
                max_particles: 4096,
                ..Default::default()
            });
        }
        assert!(validate_scene_budget(&mut world).is_ok());
        let extra = world
            .spawn(ParticleEmitter3dSource {
                max_particles: 4096,
                ..Default::default()
            })
            .id();
        assert_eq!(
            validate_scene_budget(&mut world).unwrap_err().code(),
            "nara.shot.scene_budget_exceeded"
        );
        world.despawn(extra);
        for _ in 0..391 {
            world.spawn(Trail3dSource {
                max_points: 256,
                ..Default::default()
            });
        }
        assert!(
            validate_scene_budget(&mut world)
                .unwrap_err()
                .to_string()
                .contains("trail capacity")
        );
    }

    #[test]
    fn scene_budget_rejects_gpu_emitters_above_particle_limit() {
        let mut world = World::new();
        let emitter = GpuParticleEmitter3d {
            max_particles: u32::MAX,
            ..Default::default()
        };
        world.spawn(emitter);
        assert!(validate_scene_budget(&mut world).is_ok());
        world.spawn(emitter);
        assert_eq!(
            validate_scene_budget(&mut world).unwrap_err().code(),
            "nara.shot.scene_budget_exceeded"
        );
    }

    #[test]
    fn scene_budget_shares_particle_limit_between_cpu_and_gpu_emitters() {
        let mut world = World::new();
        for max_particles in [125_000, 124_000] {
            world.spawn(GpuParticleEmitter3d {
                max_particles,
                ..Default::default()
            });
        }
        let cpu = world
            .spawn(ParticleEmitter3dSource {
                max_particles: 1_000,
                ..Default::default()
            })
            .id();
        assert!(validate_scene_budget(&mut world).is_ok());
        world
            .get_mut::<ParticleEmitter3dSource>(cpu)
            .unwrap()
            .max_particles += 1;
        assert_eq!(
            validate_scene_budget(&mut world).unwrap_err().code(),
            "nara.shot.scene_budget_exceeded"
        );
    }

    #[test]
    fn scene_budget_rejects_invalid_emission_and_lifetime() {
        for (rate, lifetime) in [
            (f32::INFINITY, 1.0),
            (1.0, f32::NAN),
            (-1.0, 1.0),
            (1.0, -1.0),
        ] {
            let mut world = World::new();
            world.spawn(ParticleEmitter3dSource {
                rate,
                lifetime,
                ..Default::default()
            });
            assert_eq!(
                validate_scene_budget(&mut world).unwrap_err().code(),
                "nara.shot.scene_budget_exceeded"
            );
        }
    }
}
