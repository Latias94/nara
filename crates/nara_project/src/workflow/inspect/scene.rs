use std::path::Path;

use nara_asset::AssetProductRef;
use nara_cook::baked_scene::{DeliveryScene, SceneFreshness};
use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{ComponentSchemaCatalog, ComponentTypeId};
use nara_scene::authoring::{
    SceneComponent, SceneDocument, SceneEntity,
    prefab::{ExpandedScene, expand_prefabs_for_editor},
};
use serde::Serialize;

pub(super) use nara_cook::source::{load_prefab, read_scene_document, schema_expansion_error};

use super::{
    Diagnostic, INSPECT_SCHEMA_VERSION, IndexedAsset, InspectError, Inspection, InspectionContext,
    authored_scene_unavailable, diagnostics_ok,
};

#[derive(Debug, Serialize)]
pub struct SceneInspection {
    pub schema_version: u32,
    pub ok: bool,
    pub asset_id: AssetId,
    pub path: String,
    pub importer: String,
    pub document_id: DocumentId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_scene: Option<DeliveryScene>,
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
    inspect_scene_with_context(&InspectionContext::open(project_dir)?, target, &mut || {
        false
    })
}

pub(in crate::workflow) fn inspect_scene_with_context(
    context: &InspectionContext,
    target: &str,
    stop: &mut dyn FnMut() -> bool,
) -> Result<SceneInspection, InspectError> {
    let index = &context.index;
    let asset = index.resolve(target)?;
    let delivery_scene = matches!(
        asset.meta().importer(),
        nara_asset::SCENE_IMPORTER | nara_asset::BAKED_SCENE_IMPORTER
    )
    .then(|| context.delivery_scene(asset, stop))
    .transpose()?;
    let mut diagnostics = index.diagnostics();
    diagnostics.extend(context.schema_diagnostics.iter().cloned());
    diagnostics.extend(delivery_scene.as_ref().and_then(DeliveryScene::diagnostic));
    let profile = nara_manifest::ProjectDelivery {
        pinned_baked_scenes: context
            .session
            .manifest()
            .delivery
            .as_ref()
            .map_or_else(Vec::new, |profile| profile.pinned_baked_scenes.clone()),
        ..Default::default()
    };
    let closure = index.inspect_dependencies(
        Some(&profile),
        &[asset],
        context.catalog.as_deref().ok(),
        super::InspectionMode::MetadataOnly,
        stop,
    )?;
    nara_cook::source::DeliveryDependencyReport::retain_inventory_diagnostics(
        &closure.scenes,
        &mut diagnostics,
    );
    diagnostics.extend(
        closure
            .diagnostics
            .into_iter()
            .filter(|diagnostic| !diagnostic.dependency_chain.is_empty()),
    );
    if let Some(scene) = &delivery_scene
        && scene.freshness == SceneFreshness::Pinned
        && scene.source_digest.is_none()
        && let Some(document_id) = scene.authored_document_id
    {
        diagnostics.push(authored_scene_unavailable(scene));
        return Ok(SceneInspection {
            schema_version: INSPECT_SCHEMA_VERSION,
            ok: diagnostics_ok(&diagnostics),
            asset_id: asset.id(),
            path: asset.path().into(),
            importer: asset.meta().importer().into(),
            document_id,
            delivery_scene,
            declared_assets: Vec::new(),
            entities: Vec::new(),
            prefab_expansion: PrefabExpansion {
                expanded_entity_count: None,
            },
            diagnostics,
        });
    }
    let asset = if asset.meta().importer() == nara_asset::BAKED_SCENE_IMPORTER {
        match index
            .select_scene(asset)
            .and_then(|selected| index.resolve_scoped(&selected.authored_asset.to_string()))
        {
            Ok(authored) => authored,
            Err(error) => return Err(error.with_context(diagnostics)),
        }
    } else {
        asset
    };
    let catalog = match context.catalog.as_deref() {
        Ok(catalog) => catalog,
        Err(error) => {
            return Err(error.clone().at_asset(asset).with_context(diagnostics));
        }
    };
    let mut document = match read_scene_document(index, asset, catalog) {
        Ok(document) => document,
        Err(error) => return Err(error.with_context(diagnostics)),
    };
    document.entities.sort_unstable_by_key(|entity| entity.id);
    let expanded_entity_count = if document.entities.iter().any(|row| row.prefab.is_some()) {
        expand(index, asset, &document, catalog, &mut diagnostics, stop)?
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
        asset_id: asset.id(),
        path: asset.path().into(),
        importer: asset.meta().importer().into(),
        document_id: document.id,
        delivery_scene,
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

pub(super) fn expand(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    document: &SceneDocument,
    catalog: &ComponentSchemaCatalog,
    diagnostics: &mut Vec<Diagnostic>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Option<ExpandedScene>, super::Cancelled> {
    let mut cancelled = false;
    let mut load_failure = None;
    let expanded = expand_prefabs_for_editor(document, catalog, |id| {
        if stop() {
            cancelled = true;
            return Err(super::Cancelled.into());
        }
        let result = load_prefab(index, id, catalog.components());
        if let Err(error) = &result {
            load_failure = error.diagnostics().first().cloned();
        }
        result
    });
    if cancelled || stop() {
        return Err(super::Cancelled);
    }
    match expanded {
        Ok(expanded) => Ok(Some(expanded)),
        Err(error) => {
            let mut diagnostic = load_failure.unwrap_or_else(|| Diagnostic::from(&error));
            diagnostic.document_id.get_or_insert(document.id);
            diagnostic.owner_ref = Some(AssetProductRef::primary(asset.id()));
            diagnostic.owner_path = Some(asset.path().into());
            if let Some(record) = diagnostic.asset_id.and_then(|id| index.record_for_id(id)) {
                diagnostic
                    .path
                    .get_or_insert_with(|| record.path().to_string());
            }
            diagnostics.push(diagnostic);
            Ok(None)
        }
    }
}
