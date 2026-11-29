//! Project-side model importing through Baozi.
#![forbid(unsafe_code)]
#![cfg(any(unix, windows))]

use nara_asset::{
    AssetImporter, AssetProductRef, ImportContext, ImportError, ImportedBundle, ImportedProduct,
    ImporterRegistry, NpakEntryKind, model::ModelAsset,
};
use nara_core::EntityUuid;
use uuid::Uuid;

mod animation;
mod appearance;
mod geometry;
mod io;

/// Importer ID written in model source sidecars.
pub const IMPORTER_ID: &str = "nara.baozi";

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
        "nara.baozi.7baa112.v4"
    }

    fn extensions(&self) -> &[&str] {
        &["glb", "gltf", "obj", "ply", "stl"]
    }

    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        let (scene, _) = io::read(bytes, ctx)?.into_parts();
        let scene = geometry::prepare(scene)?;
        let mut products = Vec::new();
        let materials = appearance::encode(&scene, ctx, &mut products)?;
        let nodes = geometry::encode(&scene, ctx, &materials, &mut products)?;
        let clips = animation::encode(&scene, ctx, &nodes, &mut products)?;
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

fn node_id(ctx: &ImportContext<'_>, index: usize) -> Result<EntityUuid, ImportError> {
    let name = format!("node:{index}");
    let uuid = Uuid::new_v5(&ctx.source_id().as_uuid(), name.as_bytes());
    EntityUuid::try_from_uuid(uuid).map_err(ImportError::adapter)
}
