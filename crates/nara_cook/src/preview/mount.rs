use std::{
    ffi::OsString,
    io,
    path::{self, Path, PathBuf},
};

use nara_asset::{
    AssetLoadError, AssetPathError, AssetProductRef, ImportError, NpakEntryKind, PREFAB_IMPORTER,
    RuntimeAssetSource, SCENE_IMPORTER,
};
use nara_core::AssetId;
use nara_manifest::{ProjectManifest, ProjectPaths};
use nara_reflect::{ComponentCodecError, ComponentSchemaCatalog};
use nara_scene::{
    authoring::{SceneDocument, SceneDocumentError},
    cook::{CookSceneError, cook_scene},
};
use thiserror::Error;

use super::{project_preview_importers, project_scene_schemas};
use crate::project::{
    ProjectCheckError, asset_scan_options, delivery_source_index, read_manifest_config,
    read_project_paths, resolve_delivery_asset,
};

#[derive(Debug, Error)]
pub enum PreviewMountError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Project(#[from] ProjectCheckError),
    #[error(transparent)]
    Importer(#[from] ImportError),
    #[error(transparent)]
    Asset(#[from] AssetLoadError),
    #[error(transparent)]
    Path(#[from] AssetPathError),
    #[error(transparent)]
    Schema(#[from] ComponentCodecError),
    #[error(transparent)]
    Document(#[from] SceneDocumentError),
    #[error(transparent)]
    Cook(#[from] CookSceneError),
    #[error("entry scene '{0}' does not have a registered nara.scene sidecar")]
    EntryScene(String),
    #[error("declare the entry scene as [delivery].scenes[0] in nara.toml")]
    MissingEntryScene,
    #[error("could not find nara.toml and its configured asset directory; set NARA_PROJECT_ROOT")]
    ProjectRoot,
    #[error("{0}")]
    SnapshotArguments(&'static str),
}

/// Mounts project assets with the manifest's asset root, ignore patterns and shared import cache.
pub fn mount_project_source(
    project: &Path,
    schemas: &ComponentSchemaCatalog,
) -> Result<RuntimeAssetSource, PreviewMountError> {
    let paths = read_project_paths(project)?;
    mount_source(project, &paths, schemas)
}

/// Mounts the authored project and resolves its configured entry scene.
pub fn mount_project_entry_scene(
    project: &Path,
    schemas: &ComponentSchemaCatalog,
) -> Result<(RuntimeAssetSource, AssetId), PreviewMountError> {
    let manifest = read_manifest_config(project)?;
    let entry = resolve_entry_scene(project, &manifest)?;
    Ok((mount_source(project, &manifest.paths, schemas)?, entry))
}

fn mount_source(
    project: &Path,
    paths: &ProjectPaths,
    schemas: &ComponentSchemaCatalog,
) -> Result<RuntimeAssetSource, PreviewMountError> {
    Ok(
        RuntimeAssetSource::from_project_dir_with_cache_and_scan_options(
            project,
            &paths.assets,
            project_preview_importers(schemas)?,
            asset_scan_options(paths),
        )?,
    )
}

fn resolve_entry_scene(
    project: &Path,
    manifest: &ProjectManifest,
) -> Result<AssetId, PreviewMountError> {
    let entry = manifest
        .delivery
        .as_ref()
        .and_then(|delivery| delivery.entry_scene())
        .ok_or(PreviewMountError::MissingEntryScene)?;
    let (database, scope) = delivery_source_index(project, &manifest.paths)?;
    let id = resolve_delivery_asset(&database, &scope, "scenes", entry)?;
    if !database
        .record_for_stable_id(id)
        .and_then(|record| record.meta())
        .is_some_and(|meta| meta.importer() == SCENE_IMPORTER)
    {
        return Err(PreviewMountError::EntryScene(entry.to_string()));
    }
    Ok(id)
}

/// Overlays a cooked editor snapshot on the regular source mount without writing authored files.
/// The snapshot replaces the configured entry scene. Prefabs resolve against the project.
pub fn mount_scene_snapshot(
    project: &Path,
    snapshot: &Path,
    schemas: &ComponentSchemaCatalog,
) -> Result<(RuntimeAssetSource, AssetId), PreviewMountError> {
    let manifest = read_manifest_config(project)?;
    let entry = resolve_entry_scene(project, &manifest)?;
    let paths = &manifest.paths;
    let authored = RuntimeAssetSource::from_project_dir_with_scan_options(
        project,
        &paths.assets,
        asset_scan_options(paths),
    )?;
    let backend = authored.backend();
    let catalog = project_scene_schemas(schemas)?;
    let document = SceneDocument::read_with(snapshot, catalog.components())?;
    let cooked = cook_scene(
        &document,
        &catalog,
        |id: AssetId| -> Result<_, Box<dyn std::error::Error>> {
            if backend
                .meta(id)
                .is_none_or(|meta| meta.importer() != PREFAB_IMPORTER)
            {
                return Err(
                    format!("asset {id} does not use the {PREFAB_IMPORTER} importer").into(),
                );
            }
            let bytes = backend.read_asset(id, None)?;
            Ok(SceneDocument::parse_with(
                std::str::from_utf8(&bytes)?,
                catalog.components(),
            )?)
        },
    )?;
    let source = mount_source(project, paths, schemas)?;
    Ok((
        source.with_product_overrides(
            [(
                AssetProductRef::primary(entry),
                NpakEntryKind::Scene,
                cooked.bytes,
            )],
            None,
        ),
        entry,
    ))
}

/// Parses the optional Snapshot Play argument of a generated game binary.
pub fn snapshot_argument(
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<Option<PathBuf>, PreviewMountError> {
    let Some(option) = arguments.next() else {
        return Ok(None);
    };
    let usage =
        || PreviewMountError::SnapshotArguments("usage: game [--editor-play <snapshot.scene.ron>]");
    if option != "--editor-play" {
        return Err(usage());
    }
    let snapshot = arguments
        .next()
        .filter(|path| !path.is_empty() && path != "--editor-play")
        .ok_or(PreviewMountError::SnapshotArguments(
            "--editor-play requires a scene snapshot path",
        ))?;
    if arguments.next().is_some() {
        return Err(usage());
    }
    Ok(Some(snapshot.into()))
}

/// Finds the Snapshot Play project from `NARA_PROJECT_ROOT`, the snapshot, or the working dir.
pub fn snapshot_project_root(snapshot: &Path) -> Result<PathBuf, PreviewMountError> {
    let configured = std::env::var_os("NARA_PROJECT_ROOT").map(PathBuf::from);
    let snapshot = path::absolute(snapshot)?;
    let current = std::env::current_dir().ok();
    configured
        .as_deref()
        .into_iter()
        .chain(snapshot.ancestors().skip(1))
        .chain(current.as_deref())
        .filter(|root| !root.as_os_str().is_empty())
        .find(|root| read_project_paths(root).is_ok_and(|paths| root.join(paths.assets).is_dir()))
        .map(Path::to_path_buf)
        .ok_or(PreviewMountError::ProjectRoot)
}
