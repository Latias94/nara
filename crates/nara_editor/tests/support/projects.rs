use super::{Workspace, copy_relay_project};
use anyhow::Result;
use nara_asset::{
    AssetMeta, PREFAB_IMPORTER, PROPERTY_ANIMATION_IMPORTER, SCENE_IMPORTER, SuffixClassification,
    classify_authoring_filename,
};
use nara_editor_core::animation_graph_preview::PropertyAnimationClip;
use nara_project::workflow::ProjectTrust;
use nara_reflect::ComponentSchemaCatalog;
use nara_scene::authoring::builtin_component_schemas;
use nara_scene::authoring::{MigrationDocumentSet, SceneDocument, migrate_spatial_sources};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

// The reference games migrate in a separate worktree. Exercise the unified schemas on the copies.
pub(crate) fn migrate_fixture_assets(root: &Path) -> Result<()> {
    let mut sources = MigrationDocumentSet::default();
    let mut scene_paths = Vec::new();
    let mut prefab_paths = BTreeMap::new();
    for entry in fs::read_dir(root.join("assets"))? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(SuffixClassification::Importer { importer, .. }) =
            classify_authoring_filename(&name.to_string_lossy())
        else {
            continue;
        };
        match importer {
            SCENE_IMPORTER => {
                sources.documents.push(SceneDocument::read(&path)?);
                scene_paths.push(path);
            }
            PREFAB_IMPORTER => {
                let meta = AssetMeta::from_ron(fs::read_to_string(
                    path.with_file_name(format!("{}.meta", name.to_string_lossy())),
                )?)?;
                sources
                    .prefabs
                    .insert(meta.id(), SceneDocument::read(&path)?);
                prefab_paths.insert(meta.id(), path);
            }
            PROPERTY_ANIMATION_IMPORTER => {
                let clip = PropertyAnimationClip::from_ron(&fs::read_to_string(&path)?)?;
                let migrated = clip.migrate_spatial_tracks()?;
                if migrated != clip {
                    fs::write(path, migrated.to_ron()?)?;
                }
            }
            _ => {}
        }
    }
    let catalog = ComponentSchemaCatalog::from_components(builtin_component_schemas()?)?;
    let original = sources.clone();
    migrate_spatial_sources(&mut sources, &catalog, &BTreeSet::new())?;
    for ((before, document), path) in original
        .documents
        .iter()
        .zip(&sources.documents)
        .zip(scene_paths)
    {
        if document != before {
            document.write(path)?;
        }
    }
    for (asset, document) in &sources.prefabs {
        if document != &original.prefabs[asset] {
            document.write(&prefab_paths[asset])?;
        }
    }
    Ok(())
}

pub(crate) fn copy_vault_project() -> tempfile::TempDir {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reference-game-3d");
    let project = tempfile::tempdir().unwrap();
    std::fs::copy(root.join("nara.toml"), project.path().join("nara.toml")).unwrap();
    let assets = project.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    for file in std::fs::read_dir(root.join("assets")).unwrap() {
        let file = file.unwrap();
        if file.file_type().unwrap().is_file() {
            std::fs::copy(file.path(), assets.join(file.file_name())).unwrap();
        }
    }
    migrate_fixture_assets(project.path()).unwrap();
    project
}

pub(crate) fn fixture() -> (tempfile::TempDir, Workspace) {
    let copy =
        copy_relay_project(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reference-game"))
            .unwrap();
    let workspace = Workspace::open(copy.path(), ProjectTrust::Untrusted, None).unwrap();
    (copy, workspace)
}
