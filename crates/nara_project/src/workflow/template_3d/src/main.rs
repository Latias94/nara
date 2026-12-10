use std::{error::Error, sync::Arc};

use game_components::Turntable;
use nara::{
    asset::{
        AssetServer, Heightfield3dAsset, Heightfield3dLoader,
        model::{Material3dAsset, Material3dDescriptor},
    },
    prelude::{
        App, AssetAppExt, Camera3d, Color, DefaultPlugins, Mesh3d, Quat, Query,
        RegisterSceneComponent, Res, RuntimeAssetSource, StandardMaterial, Transform3d, Update,
        Vec3, VirtualTime,
    },
    render_core::material::PsoManifest,
    render3d::{configure_pso_prewarm, geometry::cuboid},
    scene::{SceneManager, components::Collider3dSource},
};

#[cfg(all(feature = "editor-play", any(unix, windows)))]
mod editor_play;

const ENTRY_SCENE: &str = "{entry_scene}";

#[cfg(target_arch = "wasm32")]
fn main() {}

#[cfg(target_arch = "wasm32")]
use nara::asset::web::{wasm_bindgen, wasm_bindgen_futures};

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    async {
        RuntimeAssetSource::preload_web(nara::asset::SegmentBudgetConfig::default()).await?;
        let source = RuntimeAssetSource::from_web_preload()?.ok_or("missing prepared boot pack")?;
        let manifest = nara::render_wgpu::desktop::load_web_pso_manifest()
            .await
            .map_err(|error| {
                error
                    .as_string()
                    .unwrap_or_else(|| "could not load the web PSO manifest".into())
            })?;
        build_app(source, manifest)?.run()?;
        Ok::<(), Box<dyn Error>>(())
    }
    .await
    .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Box<dyn Error>> {
    #[cfg(all(feature = "editor-play", any(unix, windows)))]
    if let Some(snapshot) = editor_play::snapshot_argument(std::env::args_os().skip(1))? {
        return editor_play::run(&snapshot);
    }
    #[cfg(feature = "source")]
    let (source, manifest) = {
        let project = std::env::current_dir()?;
        (
            mount_project(&project)?,
            nara::render3d::read_pso_manifest(&project.join(".nara"))?,
        )
    };
    #[cfg(not(feature = "source"))]
    let (source, manifest) = {
        let path = std::env::current_exe()?.with_file_name("game.npak");
        nara::render3d::open_archive_with_pso(&path)
            .map_err(|error| format!("could not open {}: {error}", path.display()))?
    };
    build_app(source, manifest)?.run()?;
    Ok(())
}

#[cfg(all(feature = "source", any(unix, windows)))]
fn mount_project(project: &std::path::Path) -> Result<RuntimeAssetSource, Box<dyn Error>> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    let importers = {
        use nara::reflect::{ComponentSchemaCatalog, Schema};

        let schemas = ComponentSchemaCatalog::from_components([Turntable::type_schema()?])?;
        nara_project::workflow::project_preview_importers(&schemas)?
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let importers = {
        use nara::asset::{
            ImporterRegistry, cook::register_png_importer,
            heightfield::register_heightfield_importer, register_raw_importer,
        };

        let mut importers = ImporterRegistry::new();
        register_png_importer(&mut importers)?;
        register_heightfield_importer(&mut importers)?;
        #[cfg(feature = "editor-play")]
        {
            nara::render_core::shader::register_post_process_wesl_importer(&mut importers)?;
            nara::render_core::shader::register_material_3d_wesl_importer(&mut importers)?;
        }
        register_raw_importer(&mut importers)?;
        importers
    };
    Ok(
        RuntimeAssetSource::from_project_dir_with_importers_and_cache(
            project, "assets", importers,
        )?,
    )
}

fn build_app(
    source: RuntimeAssetSource,
    manifest: Option<PsoManifest>,
) -> Result<App, Box<dyn Error>> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::new(env!("CARGO_PKG_NAME")).with_process_owned_gamepad(true))?;
    if !app
        .world()
        .resource::<AssetServer>()
        .loader_registry()
        .contains::<Heightfield3dAsset>()
    {
        app.register_asset_loader(Heightfield3dLoader)?;
    }
    app.set_asset_source(source.clone())?;
    #[cfg(all(feature = "source", any(unix, windows)))]
    app.add_plugin(nara::asset_watch::ProjectImportWatchPlugin)?;
    configure_pso_prewarm(app.world_mut()?, manifest, &source)?;
    app.register_scene_component::<Turntable>()?;

    let world = app.world_mut()?;
    world.spawn((
        Camera3d {
            clear_color: Some(Color::rgb(0.025, 0.04, 0.07)),
            ..Default::default()
        },
        Transform3d::looking_at(Vec3::new(5.0, 3.8, 5.8), Vec3::new(0.0, 0.35, 0.0), Vec3::Y)
            .ok_or("invalid starter camera pose")?,
    ));

    let instance = nara::scene::switch_scene_sync(world, ENTRY_SCENE.parse()?)?;
    let entities: Vec<_> = world
        .resource::<SceneManager>()
        .entities(instance)
        .ok_or("entry scene did not activate")?
        .values()
        .copied()
        .collect();
    for entity in entities {
        let Some(collider) = world.get::<Collider3dSource>(entity) else {
            continue;
        };
        if collider.shape != "cuboid" {
            continue;
        }
        let mesh = cuboid(collider.half_extents * 2.0)?;
        let base_color = if world.get::<Turntable>(entity).is_some() {
            Color::rgb(0.95, 0.38, 0.08)
        } else {
            Color::rgb(0.16, 0.24, 0.32)
        };
        let material = Material3dAsset::new(Material3dDescriptor {
            base_color,
            ..Default::default()
        })?;
        world
            .entity_mut(entity)
            .insert((Mesh3d(mesh), StandardMaterial(Arc::new(material))));
    }

    app.add_systems(Update, spin)?;
    Ok(app)
}

fn spin(time: Res<VirtualTime>, mut beacons: Query<(&mut Transform3d, &Turntable)>) {
    for (mut transform, turntable) in &mut beacons {
        let angle = turntable.radians_per_second * time.delta_seconds();
        transform.rotation = Quat::from_rotation_y(angle) * transform.orientation();
    }
}
