use std::{borrow::Cow, fmt::Display, path::Path};

use nara_asset::{AssetProductRef, PREFAB_IMPORTER, SCENE_IMPORTER};
use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{ComponentSchema, ComponentSchemaCatalog, ComponentTypeId};
use nara_scene::authoring::{
    SceneComponent, SceneDocument, SceneEntity,
    prefab::{ExpandedScene, expand_prefabs_for_editor},
};
use serde::Serialize;

use crate::workflow::schema::{builtin_scene_catalog, scene_schema_refs};

use super::{
    Diagnostic, INSPECT_SCHEMA_VERSION, IndexedAsset, InspectError, Inspection, cached_schema,
    diagnostics_ok,
};

const DOCUMENT_BYTE_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Debug, Serialize)]
pub struct SceneInspection {
    pub schema_version: u32,
    pub ok: bool,
    pub asset_id: AssetId,
    pub path: String,
    pub importer: String,
    pub document_id: DocumentId,
    pub declared_assets: Vec<DeclaredAssetInspection>,
    pub entities: Vec<EntityInspection>,
    pub prefab_expansion: PrefabExpansion,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
pub struct DeclaredAssetInspection {
    pub alias: String,
    pub id: AssetId,
    pub hint: String,
    pub resolved_path: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct EntityInspection {
    pub id: EntityUuid,
    pub name: String,
    pub parent: Option<EntityUuid>,
    pub prefab: Option<AssetId>,
    pub components: Vec<ComponentInspection>,
}

#[derive(Debug, Serialize)]
pub struct ComponentInspection {
    pub type_id: ComponentTypeId,
    pub schema_version: u32,
    pub unknown: bool,
}

#[derive(Debug, Serialize)]
pub struct PrefabExpansion {
    /// Absent when a prefab could not be loaded or expanded.
    pub expanded_entity_count: Option<usize>,
}

/// Inspects the authored entity table and expands its prefab hierarchy in memory.
pub fn inspect_scene(project_dir: &Path, target: &str) -> Result<SceneInspection, InspectError> {
    let index = Inspection::open(project_dir)?;
    let asset = index.resolve(target)?;
    let mut diagnostics = index.diagnostics();
    let catalog = match inspection_catalog(project_dir, &mut diagnostics) {
        Ok(catalog) => catalog,
        Err(error) => {
            return Err(error.at_asset(asset).with_context(diagnostics));
        }
    };
    let mut document = match read_scene_document(&index, asset, &catalog) {
        Ok(document) => document,
        Err(error) => return Err(error.with_context(diagnostics)),
    };
    document.entities.sort_unstable_by_key(|entity| entity.id);
    let expanded_entity_count = if document.entities.iter().any(|row| row.prefab.is_some()) {
        expand(&index, asset, &document, &catalog, &mut diagnostics)
            .map(|expanded| expanded.document.entities.len())
    } else {
        Some(document.entities.len())
    };

    let declared_assets = document
        .assets
        .into_iter()
        .map(|(alias, asset)| DeclaredAssetInspection {
            alias,
            id: asset.id,
            hint: asset.hint.to_string(),
            resolved_path: index
                .record_for_id(asset.id)
                .map(|record| record.path().to_string()),
        })
        .collect();
    Ok(SceneInspection {
        schema_version: INSPECT_SCHEMA_VERSION,
        ok: diagnostics_ok(&diagnostics),
        asset_id: asset.id,
        path: asset.path().into(),
        importer: asset.meta.importer().into(),
        document_id: document.id,
        declared_assets,
        entities: document
            .entities
            .into_iter()
            .map(entity_inspection)
            .collect(),
        prefab_expansion: PrefabExpansion {
            expanded_entity_count,
        },
        diagnostics,
    })
}

pub(super) fn inspection_catalog(
    project_dir: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Cow<'static, ComponentSchemaCatalog>, InspectError> {
    let cached = cached_schema(project_dir, diagnostics).unwrap_or_default();
    let builtin = builtin_scene_catalog().map_err(schema_expansion_error)?;
    let schemas = scene_schema_refs(&cached).map_err(schema_expansion_error)?;
    if schemas.len() == builtin.components().len() {
        return Ok(Cow::Borrowed(builtin));
    }
    ComponentSchemaCatalog::from_components(schemas.into_iter().cloned())
        .map(Cow::Owned)
        .map_err(schema_expansion_error)
}

pub(super) fn schema_expansion_error(error: impl Display) -> InspectError {
    Diagnostic::error("nara.scene.expansion_schema", "schema", error.to_string()).into()
}

pub(super) fn read_scene_document(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    catalog: &ComponentSchemaCatalog,
) -> Result<SceneDocument, InspectError> {
    if !matches!(asset.meta.importer(), SCENE_IMPORTER | PREFAB_IMPORTER) {
        return Err(asset
            .locate(Diagnostic::error(
                "nara.scene.wrong_importer",
                "scene",
                format!(
                    "expected a scene or prefab, found importer {:?}",
                    asset.meta.importer()
                ),
            ))
            .into());
    }
    read_document(index, asset, catalog.components())
}

fn entity_inspection(entity: SceneEntity) -> EntityInspection {
    let mut components: Vec<_> = entity
        .components
        .iter()
        .chain(
            entity
                .prefab
                .iter()
                .flat_map(|prefab| &prefab.added_components),
        )
        .map(|(type_id, value)| ComponentInspection {
            type_id: type_id.clone(),
            schema_version: value.version().get(),
            unknown: matches!(value, SceneComponent::Unknown(_)),
        })
        .collect();
    components.sort_by(|first, second| first.type_id.cmp(&second.type_id));
    EntityInspection {
        id: entity.id,
        name: entity.name,
        parent: entity.parent,
        prefab: entity.prefab.map(|prefab| prefab.asset),
        components,
    }
}

fn read_document(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    schemas: &[ComponentSchema],
) -> Result<SceneDocument, InspectError> {
    let bytes = asset
        .read(&index.source(), DOCUMENT_BYTE_LIMIT)
        .map_err(|error| {
            asset.locate(Diagnostic::error(
                "nara.scene.read",
                "scene",
                error.to_string(),
            ))
        })?;
    let text = std::str::from_utf8(&bytes).map_err(|error| {
        asset.locate(Diagnostic::error(
            "nara.scene.invalid_utf8",
            "scene",
            error.to_string(),
        ))
    })?;
    SceneDocument::parse_with(text, schemas)
        .map_err(|error| asset.locate(Diagnostic::from(&error)).into())
}

pub(super) fn load_prefab(
    index: &Inspection,
    id: AssetId,
    schema: &[ComponentSchema],
) -> Result<SceneDocument, InspectError> {
    let Some(asset) = index
        .record_for_id(id)
        .and_then(|record| index.indexed_asset(record))
    else {
        let mut diagnostic = Diagnostic::error(
            "nara.scene.missing_prefab",
            "scene",
            format!("prefab {id} is not in the asset inventory"),
        );
        diagnostic.asset_id = Some(id);
        return Err(diagnostic.into());
    };
    if asset.meta.importer() != PREFAB_IMPORTER {
        return Err(asset
            .locate(Diagnostic::error(
                "nara.scene.wrong_prefab_importer",
                "scene",
                format!(
                    "expected a prefab, found importer {:?}",
                    asset.meta.importer()
                ),
            ))
            .into());
    }
    read_document(index, asset, schema)
}

pub(super) fn expand(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    document: &SceneDocument,
    catalog: &ComponentSchemaCatalog,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<ExpandedScene> {
    let mut load_failure = None;
    let expanded = expand_prefabs_for_editor(document, catalog, |id| {
        let result = load_prefab(index, id, catalog.components());
        if let Err(error) = &result {
            load_failure = error.diagnostics().first().cloned();
        }
        result
    });
    match expanded {
        Ok(expanded) => Some(expanded),
        Err(error) => {
            let mut diagnostic = load_failure.unwrap_or_else(|| Diagnostic::from(&error));
            diagnostic.document_id.get_or_insert(document.id);
            diagnostic.owner_ref = Some(AssetProductRef::primary(asset.id));
            diagnostic.owner_path = Some(asset.path().into());
            if let Some(record) = diagnostic.asset_id.and_then(|id| index.record_for_id(id)) {
                diagnostic
                    .path
                    .get_or_insert_with(|| record.path().to_string());
            }
            diagnostics.push(diagnostic);
            None
        }
    }
}
