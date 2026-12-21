use nara_asset::{AssetProductRef, model::is_model_extension};
#[cfg(any(unix, windows))]
use nara_asset::{MODEL_IMPORTER, PREFAB_IMPORTER};
use nara_core::{AssetId, EntityUuid, Quat, vfs::VfsPath};
#[cfg(any(unix, windows))]
use nara_editor_core::EditorProject;
use nara_editor_core::{EditorCommand, EditorError, EditorSession};
use nara_reflect::Schema;
use nara_scene::{
    authoring::{
        PrefabInstance, SceneAssetRecord, SceneComponent, SceneComponentError, SceneDocument,
        SceneEntity, prefab::expand_prefabs_for_editor,
    },
    components::ModelScene3dSource,
    spatial::Transform3d,
};
use thiserror::Error;

use super::PlacementPreview3D;

const PREFAB_SUFFIX: &str = ".prefab.ron";

#[derive(Debug, Error)]
pub enum AssetDropError3D {
    #[error("asset '{0}' is not a supported 3D model or prefab source")]
    UnsupportedAsset(VfsPath),
    #[error("asset {0} is not registered in the project")]
    MissingAsset(AssetId),
    #[error("asset '{0}' has no indexed sidecar importer")]
    MissingImporter(VfsPath),
    #[error("asset '{path}' has importer '{importer}', which does not match a supported 3D source")]
    UnsupportedImporter { path: VfsPath, importer: String },
    #[error(transparent)]
    Component(#[from] SceneComponentError),
    #[error(transparent)]
    Edit(#[from] EditorError),
}

/// Resolves a drop by project asset ID and checks the indexed sidecar against its source type.
/// Prefabs and their dependencies must already be loaded in the session's prefab library.
#[cfg(any(unix, windows))]
pub fn commit_project_asset_drop_3d(
    project: &EditorProject,
    session: &mut EditorSession,
    entity: EntityUuid,
    asset_id: AssetId,
    preview: PlacementPreview3D,
) -> Result<EntityUuid, AssetDropError3D> {
    let command = project_asset_drop_command_3d(project, session, entity, asset_id, preview)?;
    session.apply(command)?;
    Ok(entity)
}

/// Validate placement without bypassing a workspace's paired history.
#[cfg(any(unix, windows))]
pub fn project_asset_drop_command_3d(
    project: &EditorProject,
    session: &EditorSession,
    entity: EntityUuid,
    asset_id: AssetId,
    preview: PlacementPreview3D,
) -> Result<EditorCommand, AssetDropError3D> {
    if session.gesture_active() {
        return Err(EditorError::GestureActive.into());
    }
    let path = project
        .asset_hint(asset_id)
        .ok_or(AssetDropError3D::MissingAsset(asset_id))?;
    let Some((_, is_prefab)) = drop_source(&path) else {
        return Err(AssetDropError3D::UnsupportedAsset(path));
    };
    let importer = project
        .asset_importer(asset_id)
        .ok_or_else(|| AssetDropError3D::MissingImporter(path.clone()))?;
    if !matches!(
        (is_prefab, importer),
        (true, PREFAB_IMPORTER) | (false, MODEL_IMPORTER)
    ) {
        return Err(AssetDropError3D::UnsupportedImporter {
            path,
            importer: importer.to_owned(),
        });
    }
    asset_drop_command_3d(
        session,
        entity,
        SceneAssetRecord {
            id: asset_id,
            hint: path,
        },
        preview,
    )
}

fn drop_source(path: &VfsPath) -> Option<(&str, bool)> {
    let filename = path.as_str().rsplit('/').next()?;
    if filename.to_ascii_lowercase().ends_with(PREFAB_SUFFIX) {
        return Some((&filename[..filename.len() - PREFAB_SUFFIX.len()], true));
    }
    let (stem, extension) = filename.rsplit_once('.')?;
    is_model_extension(extension).then_some((stem, false))
}

/// Spawns a model source or prefab root and declares its asset alias as one Undoable edit.
/// The caller supplies a fresh entity ID. Prefab documents and their dependencies must already
/// be loaded in the session's prefab library. Project-backed callers can validate the sidecar
/// importer with `commit_project_asset_drop_3d`.
pub fn commit_asset_drop_3d(
    session: &mut EditorSession,
    entity: EntityUuid,
    asset: SceneAssetRecord,
    preview: PlacementPreview3D,
) -> Result<EntityUuid, AssetDropError3D> {
    if session.gesture_active() {
        return Err(EditorError::GestureActive.into());
    }
    let command = asset_drop_command_3d(session, entity, asset, preview)?;
    session.apply(command)?;
    Ok(entity)
}

fn asset_drop_command_3d(
    session: &EditorSession,
    entity: EntityUuid,
    asset: SceneAssetRecord,
    preview: PlacementPreview3D,
) -> Result<EditorCommand, AssetDropError3D> {
    let Some((stem, prefab)) = drop_source(&asset.hint) else {
        return Err(AssetDropError3D::UnsupportedAsset(asset.hint));
    };
    let name = if stem.trim().is_empty() {
        if prefab { "Prefab" } else { "Model" }
    } else {
        stem
    };
    let mut instance = SceneEntity::new(entity, name);
    let transform_edit = if prefab {
        instance.prefab = Some(PrefabInstance::new(asset.id));
        let original = inherited_transform(session, &instance)?.unwrap_or_default();
        let placement = preview.transform();
        let transform = Transform3d {
            translation: placement.translation,
            rotation: if placement.rotation == Quat::IDENTITY {
                original.rotation
            } else {
                (placement.rotation * original.orientation()).normalize()
            },
            ..original
        };
        let schema = Transform3d::type_schema().map_err(EditorError::from)?;
        Some(EditorCommand::SetComponent {
            entities: vec![entity],
            component: schema.id().clone(),
            value: SceneComponent::known(
                schema.version(),
                transform.encode_component().map_err(EditorError::from)?,
            ),
        })
    } else {
        instance.set(&preview.transform())?;
        instance.set(&ModelScene3dSource {
            model: AssetProductRef::primary(asset.id),
            material: None,
            enable_cameras: false,
            enable_shadows: false,
            animation_root: None,
            collider: "none".to_owned(),
        })?;
        None
    };
    let mut commands = vec![
        EditorCommand::DeclareAsset(asset),
        EditorCommand::Create(instance),
    ];
    commands.extend(transform_edit);
    Ok(EditorCommand::Batch(commands))
}

fn inherited_transform(
    session: &EditorSession,
    instance: &SceneEntity,
) -> Result<Option<Transform3d>, AssetDropError3D> {
    let mut probe = SceneDocument::new(session.document().scene().id);
    probe.entities.push(instance.clone());
    let expanded = expand_prefabs_for_editor(&probe, session.registry().catalog(), |id| {
        session
            .prefab_sources()
            .get(&id)
            .cloned()
            .ok_or(EditorError::MissingPrefab(id))
    })
    .map_err(EditorError::from)?;
    let entities = &expanded.document.entities;
    let root = entities
        .binary_search_by_key(&instance.id, |row| row.id)
        .map_err(|_| EditorError::MissingEntity(instance.id))?;
    Ok(entities[root].typed()?)
}
