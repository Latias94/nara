use std::{
    error::Error,
    ffi::OsString,
    path::{self, Path, PathBuf},
};

use game_components::game_component_schemas;
use nara::{
    asset::{AssetProductRef, NpakEntryKind, PREFAB_IMPORTER, RuntimeAssetSource, SCENE_IMPORTER},
    core::AssetId,
    ecs::World,
    render_wgpu::desktop::{DesktopPresentation, DesktopPresentationDriver},
    scene::{authoring::SceneDocument, cook::cook_scene},
    winit::supervised::{SupervisedPlayHooks, run_supervised_play},
};

use super::{ENTRY_SCENE, build_app, mount_project};

pub(super) fn snapshot_argument(
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Option<PathBuf>, &'static str> {
    let Some(option) = arguments.next() else {
        return Ok(None);
    };
    let usage = "usage: game [--editor-play <snapshot.scene.ron>]";
    if option != "--editor-play" {
        return Err(usage);
    }
    let snapshot = arguments
        .next()
        .filter(|path| !path.is_empty() && path != "--editor-play")
        .ok_or("--editor-play requires a scene snapshot path")?;
    if arguments.next().is_some() {
        return Err(usage);
    }
    Ok(Some(snapshot.into()))
}

pub(super) fn run(snapshot: &Path) -> Result<(), Box<dyn Error>> {
    let project = project_root(snapshot)?;
    let source = mount_snapshot(&project, snapshot)?;
    run_supervised_play(
        build_app(source)?,
        Box::new(DesktopPresentationDriver::default()),
        Presented,
    )
}

struct Presented;

impl SupervisedPlayHooks for Presented {
    fn is_ready(&mut self, world: &World) -> bool {
        world
            .resource::<DesktopPresentation>()
            .latest()
            .is_some_and(|frame| frame.direct_surface)
    }
}

fn project_root(snapshot: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let configured = std::env::var_os("NARA_PROJECT_ROOT").map(PathBuf::from);
    let snapshot = path::absolute(snapshot)?;
    let current = std::env::current_dir().ok();
    configured
        .as_deref()
        .into_iter()
        .chain(snapshot.ancestors().skip(1))
        .chain(current.as_deref())
        .filter(|root| !root.as_os_str().is_empty())
        .find(|root| nara_project::workflow::read_project_paths(root)
            .is_ok_and(|paths| root.join(paths.assets).is_dir()))
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            "could not find nara.toml and its configured asset directory for the snapshot; set NARA_PROJECT_ROOT".into()
        })
}

fn mount_snapshot(project: &Path, snapshot: &Path) -> Result<RuntimeAssetSource, Box<dyn Error>> {
    let entry: AssetId = ENTRY_SCENE.parse()?;
    let paths = nara_project::workflow::read_project_paths(project)?;
    let authored = RuntimeAssetSource::from_project_dir_with_scan_options(
        project,
        &paths.assets,
        nara_project::workflow::asset_scan_options(&paths),
    )?;
    if authored
        .backend()
        .meta(entry)
        .is_none_or(|meta| meta.importer() != SCENE_IMPORTER)
    {
        return Err(format!(
            "project '{}' does not register entry scene {entry} with {SCENE_IMPORTER}",
            project.display()
        )
        .into());
    }
    let project_schemas = game_component_schemas()?;
    let schemas = nara_project::workflow::project_scene_schemas(&project_schemas)?;
    let document = SceneDocument::read_with(snapshot, schemas.components())?;
    let cooked = cook_scene(&document, &schemas, |id| -> Result<_, Box<dyn Error>> {
        let backend = authored.backend();
        if backend
            .meta(id)
            .is_none_or(|meta| meta.importer() != PREFAB_IMPORTER)
        {
            return Err(format!("asset {id} does not use the {PREFAB_IMPORTER} importer").into());
        }
        let bytes = backend.read_asset(id, None)?;
        Ok(SceneDocument::parse_with(
            std::str::from_utf8(&bytes)?,
            schemas.components(),
        )?)
    })?;
    Ok(mount_project(project)?.with_product_overrides(
        [(
            AssetProductRef::primary(entry),
            NpakEntryKind::Scene,
            cooked.bytes,
        )],
        None,
    ))
}
