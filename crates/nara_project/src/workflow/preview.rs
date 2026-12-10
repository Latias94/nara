use std::sync::Arc;

use nara_asset::{
    ImportContext, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind, PREFAB_IMPORTER,
    SCENE_IMPORTER,
};
use nara_core::AssetId;
use nara_reflect::ComponentSchemaCatalog;
use nara_scene::{
    authoring::SceneDocument,
    cook::{cook_prefab, cook_scene},
};

const DOCUMENT_LIMIT: usize = 64 * 1024 * 1024;

/// Builds the stock Cook importer registry plus tracked scene and prefab adapters.
///
/// Pass the same project schemas used by the preview app and rebuild the registry if they
/// change. Mount with `RuntimeAssetSource::from_project_dir_with_importers` (or the shared cache
/// variant) and add `ProjectImportWatchPlugin` after `AssetPlugin`. The app's normal asset
/// loaders receive cooked products for scenes, prefabs, animation graphs, timelines, audio
/// mixes, localization catalogs, and data tables.
pub fn project_preview_importers(
    project_schemas: &ComponentSchemaCatalog,
) -> Result<ImporterRegistry, ImportError> {
    let schemas = super::schema::scene_schemas(project_schemas).map_err(ImportError::adapter)?;
    let schemas =
        Arc::new(ComponentSchemaCatalog::from_components(schemas).map_err(ImportError::adapter)?);
    let fingerprint = schemas.fingerprint();
    let mut importers = super::delivery::default_importers()?;
    for (importer, kind, version) in [
        (
            SCENE_IMPORTER,
            NpakEntryKind::Scene,
            "nara.scene.preview.nscn.v1",
        ),
        (
            PREFAB_IMPORTER,
            NpakEntryKind::Prefab,
            "nara.prefab.preview.nprf.v1",
        ),
    ] {
        let version = format!("{version}.{fingerprint}");
        let schemas = Arc::clone(&schemas);
        importers.register_limited_adapter(
            importer,
            version,
            DOCUMENT_LIMIT,
            move |bytes, context| {
                let document = parse_document(bytes, &schemas)?;
                let mut prefab_error = None;
                let load_prefab = |id| {
                    read_prefab(context, &schemas, id).map_err(|error| {
                        let message = error.to_string();
                        prefab_error = Some(error);
                        message
                    })
                };
                let cooked = if kind == NpakEntryKind::Scene {
                    cook_scene(&document, &schemas, load_prefab).map(|output| output.bytes)
                } else {
                    cook_prefab(context.source_id(), &document, &schemas, load_prefab)
                        .map(|output| output.bytes)
                };
                let bytes = cooked
                    .map_err(|error| prefab_error.unwrap_or_else(|| ImportError::adapter(error)))?;
                // The cooked document carries immediate and deferred runtime dependencies.
                Ok(ImportedBundle::primary_only(
                    context.source_id(),
                    kind,
                    bytes,
                    Vec::new(),
                ))
            },
        )?;
    }
    Ok(importers)
}

fn parse_document(
    bytes: &[u8],
    schemas: &ComponentSchemaCatalog,
) -> Result<SceneDocument, ImportError> {
    let source = str::from_utf8(bytes).map_err(ImportError::adapter)?;
    SceneDocument::parse_with(source, schemas.components()).map_err(ImportError::adapter)
}

fn read_prefab(
    context: &ImportContext<'_>,
    schemas: &ComponentSchemaCatalog,
    id: AssetId,
) -> Result<SceneDocument, ImportError> {
    let (bytes, meta) = context.read_dependency_source_with_meta(id, DOCUMENT_LIMIT)?;
    if meta.importer() != PREFAB_IMPORTER {
        return Err(ImportError::adapter(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "asset {id} uses {}, expected {PREFAB_IMPORTER}",
                meta.importer()
            ),
        )));
    }
    parse_document(&bytes, schemas)
}
