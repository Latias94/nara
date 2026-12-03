use std::{
    collections::BTreeSet,
    io::{self, Seek},
    sync::{Arc, mpsc},
    time::Duration,
};

use nara::{
    MinimalPlugins,
    app::{
        AddPluginsError, App, AppRunError, CoreStage, FixedTime, PluginError, RuntimeTimeSettings,
        TimeSettingsError,
    },
    asset::{
        AssetError, AssetLoadError, AssetProductRef, Assets, NpakEntryKind, RuntimeAssetSource,
        cooked::{NpakArchive, NpakError},
        image::ImageAsset,
        load_asset_product_sync,
        model::Material3dAsset,
        set_runtime_asset_source,
        source::asset_product_path,
    },
    core::visual_verification::{Backend, open_regular, validate_png_output},
    ecs::{Entity, IntoScheduleConfigs, World, bevy_ecs::query::With},
    render_core::{
        Extent2d, ExtractedViews, RenderFrameBuilder, RenderFramePacketError,
        RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderImageTargets,
        RenderPlugin, RenderTarget,
        image::{ImagePlugin, ImagePreparePlugin},
        runtime_integration::RenderExtractSet,
    },
    render_wgpu::{
        GpuContext, GpuDeviceRequirements, Renderer, WgpuImageOutput, WgpuRenderError, wgpu,
    },
    render2d::{
        Camera2dPlugin,
        animation::SpriteAnimationPlugin,
        camera::CameraRig2dPlugin,
        particles::ParticlePlugin,
        sprite::{SpritePropertyAnimationPlugin, SpriteSourceHydrationPlugin},
        sprite_render::SpriteRenderPlugin,
        tilemap::TilemapSourceHydrationPlugin,
    },
    render3d::{
        ModelScene3d, ModelSceneError, Render3dPlugin,
        vfx::{ParticleEmitter3d, Trail3d},
    },
    scene::{
        SceneAsset, SceneError, SceneSpawnOptions,
        animation::{AnimationPlugin, TweenPlugin},
        components::{ModelScene3dSource, ParticleEmitter3dSource, Trail3dSource},
        cooked::{CookedSceneError, UnknownComponentPolicy},
        spatial::propagate_spatial_3d,
        switch_scene_asset_sync_with_options,
    },
    ui::UiPlugin,
};
use serde_json::{Value, json};

use crate::{
    args::Options,
    camera, diagnostic,
    pixels::{self, PixelError},
};

const GPU_TIMEOUT: Duration = Duration::from_secs(30);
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
    #[error("no active camera in the cooked scene. Provide --camera-2d or --camera-3d")]
    NoCamera,
    #[error("{0}")]
    InvalidCamera(String),
    #[error(transparent)]
    Reference(PixelError),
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
    #[error("GPU image readback failed: {0}")]
    Readback(#[source] Box<dyn std::error::Error>),
    #[error("{0}")]
    SceneBudget(String),
}

impl CaptureError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::SceneSelection(..) => "nara.shot.scene_selection",
            Self::NoCamera => "nara.shot.no_camera",
            Self::InvalidCamera(_) => "nara.shot.invalid_arguments",
            Self::Reference(_) => "nara.shot.invalid_reference",
            Self::Output(_) => "nara.shot.output_failed",
            Self::Archive(_) | Self::ArchiveIo(_) => "nara.shot.invalid_archive",
            Self::SceneBudget(_) => "nara.shot.scene_budget_exceeded",
            Self::Scene(_) | Self::ScenePayload(_) | Self::Assets(_) | Self::Model(_) => {
                "nara.shot.scene_load_failed"
            }
            Self::Gpu(_) | Self::MissingOutput | Self::Readback(_) => "nara.shot.gpu_failed",
            _ => "nara.shot.capture_failed",
        }
    }
}

pub fn run(options: &Options) -> Result<Value, CaptureError> {
    let archive_path = options.archive.as_path();
    let protected: Vec<_> = std::iter::once(archive_path)
        .chain(options.compare.as_deref())
        .collect();
    let out = validate_png_output(&options.out, &protected)
        .map_err(|error| CaptureError::Output(error.into()))?;
    let mut file = open_regular(archive_path)?;
    let archive = NpakArchive::from_file(file.try_clone()?)?;
    file.rewind()?;
    let archive_blake3 = blake3::Hasher::new()
        .update_reader(&mut file)?
        .finalize()
        .to_hex()
        .to_string();
    let scene = select_scene(&archive, options.scene.as_deref())?;
    let asset = SceneAsset::from_cooked(archive.read_product_kind(scene, NpakEntryKind::Scene)?)?;
    let reference = options
        .compare
        .as_deref()
        .map(|path| pixels::read_reference(path, options.width, options.height))
        .transpose()
        .map_err(CaptureError::Reference)?;

    let extent =
        Extent2d::new(options.width, options.height).ok_or(CaptureError::IncompleteTarget)?;
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
    let fixed_dt = options.fixed_dt();
    let mut app = preview_app(image, fixed_dt)?;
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
            unknown_components: UnknownComponentPolicy::Skip,
            skip_unregistered_dependencies: true,
        },
    )
    .map_err(Box::new)?;
    validate_scene_budget(world)?;
    prepare_models_and_textures(world)?;
    let target = RenderTarget::Image(image.image());
    let explicit = options
        .camera
        .map(|spec| camera::spawn_override(world, spec, target, options.height))
        .transpose()
        .map_err(CaptureError::InvalidCamera)?;
    app.add_systems(
        CoreStage::Extract,
        (move |world: &mut World| camera::route(world, target, explicit))
            .after(propagate_spatial_3d)
            .before(RenderExtractSet::AdditionalViews),
    )?;

    for _ in 0..options.steps {
        app.update_with_delta(fixed_dt)?;
    }
    app.update_with_delta(Duration::ZERO)?;
    if !app
        .world()
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .any(|view| view.target == target)
    {
        return Err(CaptureError::NoCamera);
    }
    let default_light_applied =
        options.default_light && camera::apply_default_light(app.world_mut()?, target);
    if default_light_applied {
        app.update_with_delta(Duration::ZERO)?;
    }

    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    match options.backend {
        Backend::Auto => {}
        Backend::Dx12 => descriptor.backends = wgpu::Backends::DX12,
        Backend::Vulkan => descriptor.backends = wgpu::Backends::VULKAN,
        Backend::Metal => descriptor.backends = wgpu::Backends::METAL,
        Backend::Gl => descriptor.backends = wgpu::Backends::GL,
    }
    let requirements = app.world().resource::<GpuDeviceRequirements>().clone();
    let gpu =
        GpuContext::request_with_requirements(wgpu::Instance::new(descriptor), None, requirements)?;
    let mut renderer = Renderer::new(gpu.clone());
    renderer.adopt_passes(app.world_mut()?)?;
    let generation =
        RenderFrameSourceGeneration::try_acquire().ok_or(CaptureError::IncompleteTarget)?;
    let mut last_image = None;
    for index in 1..=options.frames {
        if index > 1 {
            app.update_with_delta(Duration::ZERO)?;
        }
        let world = app.world();
        let views = world.resource::<ExtractedViews>();
        let mut frame = RenderFrameBuilder::new(generation, u64::from(index), views);
        frame.add_image_targets(views.image_targets());
        let output = renderer.render_frame(world, &frame.build()?, &[])?;
        wait(&gpu, output.report.submission)?;
        last_image = output
            .images
            .into_iter()
            .find_map(|(packet, output)| (packet == image).then_some(output));
    }
    let last_image = last_image.ok_or(CaptureError::MissingOutput)?;
    let mut rgba = readback(&gpu, &last_image)?;
    renderer.check_errors()?;
    let world = app.world();
    let resolved = world
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .find(|view| view.target == target)
        .and_then(|view| camera::describe(world, view, options.camera))
        .ok_or(CaptureError::NoCamera)?;
    let fixed_steps = world.resource::<FixedTime>().tick();
    let adapter = gpu.adapter().get_info();
    pixels::convert(&mut rgba, options.conversion);
    let comparison = reference
        .as_ref()
        .zip(options.compare.as_deref())
        .map(|(reference, path)| pixels::compare(&rgba, reference, path, options.budget));
    let mut diagnostics = Vec::new();
    let mut skipped_components = Vec::new();
    for component in spawned.skipped_components {
        let hash = format!("{:016x}", component.type_hash);
        let mut warning = diagnostic(
            "nara.shot.skipped_component",
            "warning",
            &format!(
                "Skipped {} rows for unregistered component type {hash} and any animation tracks targeting those rows.",
                component.row_count
            ),
        );
        warning["asset_id"] = json!(scene.source_id().to_string());
        diagnostics.push(warning);
        skipped_components.push(json!({"type_hash": hash, "row_count": component.row_count}));
    }
    for (product, kind) in spawned.skipped_dependencies {
        let mut warning = diagnostic(
            "nara.shot.skipped_dependency",
            "warning",
            &format!("Skipped {kind:?} product {product} because no preview loader is installed."),
        );
        warning["asset_id"] = json!(product.source_id().to_string());
        diagnostics.push(warning);
    }
    let ok = comparison
        .as_ref()
        .is_none_or(|value| value["passed"] == true);
    if !ok {
        diagnostics.push(diagnostic(
            "nara.shot.visual_mismatch",
            "error",
            "The image exceeds one or more configured visual tolerances.",
        ));
    }
    validate_png_output(&out, &protected).map_err(|error| CaptureError::Output(error.into()))?;
    let image_blake3 = pixels::write_png(&out, &rgba, options.width, options.height)
        .map_err(CaptureError::Output)?;
    Ok(json!({
        "ok": ok, "diagnostics": diagnostics, "out": out.to_string_lossy(),
        "scene_id": scene.source_id().to_string(), "scene_path": asset_product_path(scene).as_str(),
        "archive_blake3": archive_blake3, "image_blake3": image_blake3, "camera": resolved,
        "width": options.width, "height": options.height, "steps": fixed_steps, "frames": options.frames,
        "fixed_dt_ns": fixed_dt.as_nanos() as u64, "color_conversion": options.conversion.name(),
        "default_light_applied": default_light_applied,
        "pixel_summary": pixels::summarize(&rgba), "comparison": comparison, "skipped_components": skipped_components,
        "adapter": {
            "name": adapter.name, "backend": adapter.backend.to_str(),
            "device_type": format!("{:?}", adapter.device_type), "vendor_id": adapter.vendor, "device_id": adapter.device,
            "driver": adapter.driver, "driver_info": adapter.driver_info,
        },
    }))
}

fn validate_scene_budget(world: &mut World) -> Result<(), CaptureError> {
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
        particles = particles.saturating_add(limit);
        if particles > MAX_SCENE_PARTICLES {
            return Err(CaptureError::SceneBudget(format!(
                "Scene particle capacity exceeds {MAX_SCENE_PARTICLES}"
            )));
        }
    }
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

fn preview_app(image: RenderImagePacket, fixed_dt: Duration) -> Result<App, CaptureError> {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)?
        .add_plugins((
            ImagePlugin,
            AnimationPlugin,
            TweenPlugin,
            SpriteAnimationPlugin,
            ParticlePlugin,
            SpriteSourceHydrationPlugin,
            TilemapSourceHydrationPlugin,
            SpritePropertyAnimationPlugin,
        ))?
        .add_plugins((
            RenderPlugin::default(),
            Camera2dPlugin,
            CameraRig2dPlugin,
            ImagePreparePlugin,
            SpriteRenderPlugin,
            Render3dPlugin,
            UiPlugin,
        ))?;
    app.insert_resource(FixedTime::new(fixed_dt)?)?
        .insert_resource(RuntimeTimeSettings::default().with_max_delta(Duration::from_secs(1))?)?;
    app.world_mut()?
        .resource_mut::<RenderImageTargets>()
        .insert(image);
    Ok(app)
}

fn select_scene(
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
            let id = selector.parse().ok();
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

fn wait(gpu: &GpuContext, submission: wgpu::SubmissionIndex) -> Result<(), CaptureError> {
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(GPU_TIMEOUT),
        })
        .map_err(|error| CaptureError::Readback(Box::new(error)))?;
    Ok(())
}

fn readback(gpu: &GpuContext, image: &WgpuImageOutput) -> Result<Vec<u8>, CaptureError> {
    let texture = image.native_texture().ok_or(CaptureError::MissingOutput)?;
    let extent = texture.size();
    let row = extent.width * 4;
    let stride = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara-shot readback"),
        size: u64::from(stride) * u64::from(extent.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
        },
        extent,
    );
    let submission = gpu.queue().submit([encoder.finish()]);
    let (send, receive) = mpsc::channel();
    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = send.send(result);
    });
    wait(gpu, submission)?;
    receive
        .recv_timeout(GPU_TIMEOUT)
        .map_err(|error| CaptureError::Readback(Box::new(error)))?
        .map_err(|error| CaptureError::Readback(Box::new(error)))?;
    let bytes = slice
        .get_mapped_range()
        .map_err(|error| CaptureError::Readback(Box::new(error)))?;
    let mut rgba = Vec::with_capacity((row * extent.height) as usize);
    for padded in bytes.chunks_exact(stride as usize) {
        rgba.extend_from_slice(&padded[..row as usize]);
    }
    drop(bytes);
    buffer.unmap();
    Ok(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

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
