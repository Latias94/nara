use std::sync::Arc;

use nara_asset::{
    AssetDependencyEdge, AssetImporter, ImportContext, ImportError, ImportedBundle,
    ImportedProduct, ImporterRegistry, NpakEntryKind, PREFAB_IMPORTER, SCENE_IMPORTER,
};
use nara_core::AssetId;
use nara_reflect::ComponentSchemaCatalog;
use nara_scene::{
    MAX_SOURCE_DOCUMENT_BYTES,
    authoring::SceneDocument,
    cook::{cook_prefab, cook_scene},
};

mod mount;
pub use mount::{
    PreviewMountError, mount_project_entry_scene, mount_project_source, mount_scene_snapshot,
    snapshot_argument, snapshot_project_root,
};

#[path = "delivery/document_links.rs"]
pub(super) mod document_links;

/// Builds the stock Cook importer registry plus tracked scene and prefab adapters.
///
/// Pass the same project schemas used by the preview app and rebuild the registry if they
/// change. Mount with `RuntimeAssetSource::from_project_dir_with_importers` (or the shared cache
/// variant) and add `ProjectImportWatchPlugin` after `AssetPlugin`. The app's normal asset
/// loaders receive cooked products for scenes, prefabs, animation graphs, timelines, audio
/// mixes, localization catalogs, and data tables.
///
/// Scene and prefab bundles list immediate product dependencies. Deferred links remain in the
/// cooked document, and nested prefab source reads feed the import cache and watcher.
pub fn project_preview_importers(
    project_schemas: &ComponentSchemaCatalog,
) -> Result<ImporterRegistry, ImportError> {
    preview_importers(super::delivery::default_importers()?, project_schemas)
}

fn preview_importers(
    mut importers: ImporterRegistry,
    project_schemas: &ComponentSchemaCatalog,
) -> Result<ImporterRegistry, ImportError> {
    // The Cook adapter caches a descriptor awaiting the linked shader proof. Preview
    // reads the source RON so the loader can validate the live shader and track images.
    importers.unregister(nara_asset::MATERIAL_2D_IMPORTER);
    let schemas = Arc::new(project_scene_schemas(project_schemas).map_err(ImportError::adapter)?);
    let fingerprint = schemas.fingerprint();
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
        importers.register(PreviewDocumentImporter {
            importer,
            kind,
            version: format!("{version}.{}.{fingerprint}", document_links::LINK_VERSION),
            schemas: Arc::clone(&schemas),
        })?;
    }
    Ok(importers)
}

/// Builds the combined project and stock schema catalog used by preview scene and prefab import.
pub fn project_scene_schemas(
    project_schemas: &ComponentSchemaCatalog,
) -> Result<ComponentSchemaCatalog, nara_reflect::ComponentCodecError> {
    let schemas = super::schema::scene_schemas(project_schemas)?;
    ComponentSchemaCatalog::from_components(schemas)
        .map_err(|error| nara_reflect::ComponentCodecError::Message(error.to_string()))
}

struct PreviewDocumentImporter {
    importer: &'static str,
    kind: NpakEntryKind,
    version: String,
    schemas: Arc<ComponentSchemaCatalog>,
}

impl AssetImporter for PreviewDocumentImporter {
    fn id(&self) -> &str {
        self.importer
    }

    fn version(&self) -> &str {
        &self.version
    }

    fn source_limit(&self) -> usize {
        MAX_SOURCE_DOCUMENT_BYTES
    }

    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        let document = parse_document(bytes, &self.schemas)?;
        let mut prefab_error = None;
        let load_prefab = |id| {
            read_prefab(context, &self.schemas, id).map_err(|error| {
                let message = error.to_string();
                prefab_error = Some(error);
                message
            })
        };
        let cooked = if self.kind == NpakEntryKind::Scene {
            cook_scene(&document, &self.schemas, load_prefab)
                .map(|output| (output.bytes, output.asset_dependencies))
        } else {
            cook_prefab(context.source_id(), &document, &self.schemas, load_prefab)
                .map(|output| (output.bytes, output.asset_dependencies))
        };
        let (bytes, dependencies) =
            cooked.map_err(|error| prefab_error.unwrap_or_else(|| ImportError::adapter(error)))?;
        Ok(ImportedBundle::primary_only(
            context.source_id(),
            self.kind,
            bytes,
            dependencies,
        ))
    }

    fn product_dependency_edges(
        &self,
        product: &ImportedProduct,
    ) -> Result<Vec<AssetDependencyEdge>, ImportError> {
        document_links::dependency_edges(product.kind, &product.bytes).map_err(ImportError::adapter)
    }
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
    let (bytes, meta) = context.read_dependency_source_with_meta(id, MAX_SOURCE_DOCUMENT_BYTES)?;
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
