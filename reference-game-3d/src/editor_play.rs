use std::path::{self, Path, PathBuf};

use nara::{
    app::App,
    asset::{
        AssetPathScope, AssetProductRef, AssetScanMode, AssetScanOptions, AssetSourcePath,
        ImportContext, ImporterRegistry, NpakEntryKind, ProjectAssetDatabase, RuntimeAssetSource,
        source::ProjectAssetSource,
    },
    audio::register_audio_importer,
    core::{AssetId, DocumentId, vfs::DirAssetSource},
    ecs::World,
    nav::bake::{MAX_NAV_RECIPE_SOURCE_BYTES, bake_recipe_with_scene_overrides},
    reflect::{ComponentSchemaCatalog, RegisterRuntimeAccess, RuntimeComponentPermissions},
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentationDriver},
    scene::{
        authoring::{SceneDocument, prefab::expand_prefabs},
        bridge::live::LiveStartupScene,
        cook::cook_flattened_scene,
        spatial::Transform,
    },
    winit::supervised::{SupervisedPlayHooks, run_supervised_play},
};
use nara_asset::{cook::register_png_importer, register_raw_importer};
use nara_manifest::{ProjectManifest, ProjectPaths};

use crate::{GameResult, drone::VAULT_NAV, simulation::VAULT_SCENE};

pub(super) fn run(mut app: App, document: DocumentId) -> GameResult<()> {
    app.add_plugin(nara_asset::watch::ProjectImportWatchPlugin)?;
    app.insert_resource(LiveStartupScene {
        document,
        asset: VAULT_SCENE.parse()?,
    })?;
    app.add_plugin(nara::LiveBridgePlugin)?;
    app.register_runtime_access::<Transform>(RuntimeComponentPermissions::read_write())?;
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    if app
        .world()
        .contains_resource::<nara::dev_runtime::DevLaunchConfig>()
    {
        app.run()?;
        return Ok(());
    }
    run_supervised_play(
        app,
        Box::new(DesktopPresentationDriver::default()),
        RelayVaultHooks,
    )
}

struct RelayVaultHooks;

impl SupervisedPlayHooks for RelayVaultHooks {
    fn is_ready(&mut self, world: &World) -> bool {
        world
            .resource::<DesktopPresentation>()
            .latest()
            .is_some_and(|frame| frame.direct_surface && frame.world_instances > 0)
    }
}

const RECIPE: &str = "vault.nav3d.ron";
const ROOM: &str = "vault-lighting.scene.ron";

pub(super) fn project_root(snapshot: &Path, archive: Option<&Path>) -> GameResult<PathBuf> {
    let configured = std::env::var_os("NARA_PROJECT_ROOT").map(PathBuf::from);
    let snapshot = path::absolute(snapshot)?;
    let archive = archive.map(path::absolute).transpose()?;
    let current = std::env::current_dir().ok();
    find_project_root(configured.as_deref(), &snapshot, current.as_deref(), archive.as_deref())
        .ok_or_else(|| {
            "could not find a Relay Vault project with nara.toml and a registered asset directory containing vault.nav3d.ron; set NARA_PROJECT_ROOT"
                .into()
        })
}

fn find_project_root(
    configured: Option<&Path>,
    snapshot: &Path,
    current: Option<&Path>,
    archive: Option<&Path>,
) -> Option<PathBuf> {
    let checkout = current.map(|directory| directory.join("reference-game-3d"));
    configured
        .into_iter()
        .chain(snapshot.ancestors().skip(1))
        .chain(current)
        .chain(checkout.as_deref())
        .chain(
            archive
                .into_iter()
                .flat_map(|path| path.ancestors().skip(1)),
        )
        .filter(|root| !root.as_os_str().is_empty())
        .find(|root| {
            read_paths(root).is_ok_and(|paths| root.join(paths.assets).join(RECIPE).is_file())
        })
        .map(Path::to_path_buf)
}

#[cfg(test)]
pub(super) fn mount_snapshot(
    project: &Path,
    snapshot: &Path,
    archive: Option<&Path>,
) -> GameResult<RuntimeAssetSource> {
    mount_snapshot_with_identity(project, snapshot, archive).map(|(source, _)| source)
}

pub(super) fn mount_snapshot_with_identity(
    project: &Path,
    snapshot: &Path,
    archive: Option<&Path>,
) -> GameResult<(RuntimeAssetSource, DocumentId)> {
    let scene_id: AssetId = VAULT_SCENE.parse()?;
    let schemas = ComponentSchemaCatalog::from_components(nara_cook::schema::scene_schemas(
        &ComponentSchemaCatalog::default(),
    )?)?;
    let scene = SceneDocument::read_with(snapshot, schemas.components())?;
    let document = scene.id;
    let nav_id: AssetId = VAULT_NAV.parse()?;
    let paths = read_paths(project)?;
    let root = AssetSourcePath::new(paths.assets.as_str())?;
    let directory = DirAssetSource::new(project)?;
    let database = ProjectAssetDatabase::scan_with_options(
        project,
        std::slice::from_ref(&root),
        AssetScanMode::ReadOnly,
        &scan_options(&paths),
    )?;
    let recipe_meta = database
        .record_for_stable_id(nav_id)
        .and_then(|row| row.meta())
        .filter(|meta| meta.importer() == "nara.nav-mesh-3d")
        .ok_or("the vault navigation recipe is missing its registered sidecar")?;
    let sources = ProjectAssetSource::new(&directory, &database);
    let context = ImportContext::new(recipe_meta, "snapshot")
        .with_project_source(&sources, AssetPathScope::under(root));
    let io = context
        .dependency_io()
        .ok_or("the vault navigation recipe has no asset root")?;
    let recipe = io.read_path(RECIPE, MAX_NAV_RECIPE_SOURCE_BYTES)?;

    let scene = if scene.entities.iter().any(|row| row.prefab.is_some()) {
        expand_prefabs(&scene, &schemas, |id| -> GameResult<SceneDocument> {
            let bytes = context.read_dependency_source(id, 64 * 1024 * 1024)?;
            Ok(SceneDocument::parse_with(
                std::str::from_utf8(&bytes)?,
                schemas.components(),
            )?)
        })?
        .document
    } else {
        scene
    };
    let cooked = cook_flattened_scene(&scene, &schemas)?;
    let nav = bake_recipe_with_scene_overrides(&recipe, &context, &[(ROOM, &scene)])?;
    let overrides = [
        (
            AssetProductRef::primary(scene_id),
            NpakEntryKind::Scene,
            cooked.bytes,
        ),
        (
            AssetProductRef::primary(nav_id),
            NpakEntryKind::NavMesh3d,
            nav.encode_cooked(),
        ),
    ];
    let archive = archive
        .map(|path| {
            RuntimeAssetSource::from_npak(path)
                .map_err(|error| format!("could not open {}: {error}", path.display()))
        })
        .transpose()?;
    let project = open_project_assets(project, &paths)?;
    Ok((project.with_product_overrides(overrides, archive), document))
}

fn read_paths(project: &Path) -> GameResult<ProjectPaths> {
    Ok(ProjectManifest::parse_toml(&std::fs::read_to_string(project.join("nara.toml"))?)?.paths)
}

fn scan_options(paths: &ProjectPaths) -> AssetScanOptions {
    AssetScanOptions {
        ignore_patterns: paths.ignore.clone(),
    }
}

fn open_project_assets(project: &Path, paths: &ProjectPaths) -> GameResult<RuntimeAssetSource> {
    let mut importers = ImporterRegistry::new();
    nara_import_baozi::register(&mut importers)?;
    register_png_importer(&mut importers)?;
    register_audio_importer(&mut importers)?;
    nara::render_core::shader::register_post_process_wesl_importer(&mut importers)?;
    nara::render_core::shader::register_compute_wesl_importer(&mut importers)?;
    nara::pbr_shader::register_material_3d_wesl_importer(&mut importers)?;
    nara::ui::authoring::register_fret_importers(&mut importers)?;
    register_raw_importer(&mut importers)?;
    Ok(
        RuntimeAssetSource::from_project_dir_with_cache_and_scan_options(
            project,
            &paths.assets,
            importers,
            scan_options(paths),
        )?,
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn snapshot_play_cooks_physics_audio_camera_and_pose_components() -> GameResult<()> {
        let project = Path::new(env!("CARGO_MANIFEST_DIR"));
        let temporary = tempfile::tempdir()?;
        let snapshot = temporary.path().join("preview.scene.ron");
        let scene = fs::read_to_string(project.join("assets").join(ROOM))?;
        let (prefix, rest) = scene.split_once("components: {").expect("vault entity");
        fs::write(
            &snapshot,
            format!(
                r#"{prefix}components: {{
            "nara.Damping3d": (linear: 0.25, angular: 0.5),
            "nara.AudioOcclusion": (factor: 0.3),
            "nara.CameraShake": (max_translation: (0.1,0.1,0.1), max_rotation: (0.03,0.03,0.03), frequency: 10.0),
            "nara.AnimationRetargetMap": (),
            {rest}"#
            ),
        )?;
        mount_snapshot(project, &snapshot, None)?;
        Ok(())
    }

    #[test]
    fn snapshot_project_discovery_prefers_configured_and_local_sources() -> GameResult<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path();
        let current = root.join("checkout");
        let fallback = current.join("reference-game-3d");
        let archive_root = root.join("archive-project");
        let snapshot_root = root.join("snapshot-project");
        let configured = root.join("configured-project");
        for project in [&fallback, &archive_root, &snapshot_root, &configured] {
            fs::create_dir_all(project.join("assets"))?;
            fs::write(project.join("nara.toml"), include_str!("../nara.toml"))?;
            fs::write(project.join("assets").join(RECIPE), [])?;
        }
        let archive = nara::scene::cooked::boot::project_cooked_archive(&archive_root);
        let snapshot = snapshot_root.join("drafts/preview.scene.ron");
        let loose = root.join("preview.scene.ron");
        let find = |configured, snapshot, archive| {
            find_project_root(configured, snapshot, Some(&current), archive)
        };
        assert_eq!(
            find(Some(configured.as_path()), &snapshot, Some(&archive)),
            Some(configured.clone())
        );
        fs::remove_file(configured.join("nara.toml"))?;
        assert_eq!(
            find(Some(configured.as_path()), &snapshot, Some(&archive)),
            Some(snapshot_root)
        );
        assert_eq!(find(None, &loose, Some(&archive)), Some(fallback));
        assert_eq!(
            find_project_root(None, &loose, None, Some(&archive)),
            Some(archive_root)
        );

        fs::create_dir(current.join("assets"))?;
        fs::write(current.join("nara.toml"), include_str!("../nara.toml"))?;
        fs::write(current.join("assets").join(RECIPE), [])?;
        assert_eq!(find(None, &loose, None), Some(current.clone()));
        Ok(())
    }

    #[test]
    fn editor_play_mount_imports_post_process_and_compute_wgsl_sources() -> GameResult<()> {
        const POST_ID: &str = "0193f300-657f-7000-8000-000000000099";
        const POST_WGSL: &str = r#"
@group(0) @binding(0) var source_texture: texture_2d<f32>;
@group(0) @binding(1) var source_sampler: sampler;
@fragment fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let uv = position.xy / vec2<f32>(textureDimensions(source_texture));
    return textureSample(source_texture, source_sampler, uv);
}
"#;
        let temporary = tempfile::tempdir()?;
        let assets = temporary.path().join("assets");
        fs::create_dir(&assets)?;
        fs::write(assets.join("grade.post.wgsl"), POST_WGSL)?;
        fs::write(
            assets.join("grade.post.wgsl.meta"),
            format!(
                r#"AssetMeta(id: "{POST_ID}", importer: "nara.post-process-shader", settings: ())"#
            ),
        )?;
        const COMPUTE_ID: &str = "0193f300-657f-7000-8000-000000000098";
        const COMPUTE_WGSL: &str = "@compute @workgroup_size(8) fn step() {}";
        fs::write(assets.join("step.compute.wgsl"), COMPUTE_WGSL)?;
        fs::write(
            assets.join("step.compute.wgsl.meta"),
            format!(
                r#"AssetMeta(id: "{COMPUTE_ID}", importer: "nara.compute-shader", settings: ())"#
            ),
        )?;
        let source = open_project_assets(temporary.path(), &ProjectPaths::default())?;
        let loaded = nara::asset::prepare_asset(
            &source,
            POST_ID.parse()?,
            &nara::render_core::shader::PostProcessShaderLoader,
        )?;
        assert_eq!(loaded.value().wgsl(), POST_WGSL);
        let compute = nara::asset::prepare_asset(
            &source,
            COMPUTE_ID.parse()?,
            &nara::render_core::shader::ComputeShaderLoader,
        )?;
        assert_eq!(compute.value().wgsl(), COMPUTE_WGSL);
        assert_eq!(compute.value().primary_entry().workgroup_size, [8, 1, 1]);
        Ok(())
    }
}
