//! Project-side model importing through Baozi.
#![forbid(unsafe_code)]
#![cfg(any(unix, windows))]

use std::collections::HashMap;

use nara_asset::{
    AssetImporter, AssetProductRef, ImportContext, ImportError, ImportedBundle, ImportedProduct,
    ImporterRegistry, MODEL_EXTENSIONS, NpakEntryKind, model::ModelAsset,
};
use nara_core::EntityUuid;
use uuid::Uuid;

mod animation;
mod appearance;
mod geometry;
mod io;

/// Importer ID written in model source sidecars.
pub use nara_asset::MODEL_IMPORTER as IMPORTER_ID;

/// Registers STL, OBJ, PLY, glTF, and GLB source discovery and conversion.
pub fn register(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register(BaoziImporter)
}

struct BaoziImporter;

impl AssetImporter for BaoziImporter {
    fn id(&self) -> &str {
        IMPORTER_ID
    }

    fn version(&self) -> &str {
        "nara.baozi.v1"
    }

    fn extensions(&self) -> &[&str] {
        MODEL_EXTENSIONS
    }

    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        let report = io::read(bytes, ctx)?;
        let format = report.format.id;
        let scene = geometry::prepare(report.scene, format)?;
        let mut products = Vec::new();
        let materials = appearance::encode(&scene, format, ctx, &mut products)?;
        let geometry::EncodedGeometry {
            nodes,
            instance_nodes,
        } = geometry::encode(&scene, format, ctx, &materials, &mut products)?;
        let clips = animation::encode(&scene, ctx, &nodes, &instance_nodes, &mut products)?;
        let model = ModelAsset::with_animations(nodes, clips).map_err(ImportError::adapter)?;
        let primary = ImportedProduct::new(
            AssetProductRef::primary(ctx.source_id()),
            NpakEntryKind::Model,
            model.encode_cooked().map_err(ImportError::adapter)?,
            model
                .dependencies()
                .map(|(reference, _)| reference)
                .collect(),
        );
        ImportedBundle::new(primary, products)
    }
}

fn node_id(ctx: &ImportContext<'_>, name: &str) -> Result<EntityUuid, ImportError> {
    let uuid = Uuid::new_v5(&ctx.source_id().as_uuid(), name.as_bytes());
    EntityUuid::try_from_uuid(uuid).map_err(ImportError::adapter)
}

fn name_counts<'name>(names: impl Iterator<Item = &'name str>) -> HashMap<&'name str, usize> {
    let mut counts = HashMap::new();
    for name in names.filter(|name| !name.is_empty()) {
        *counts.entry(name).or_insert(0) += 1;
    }
    counts
}
