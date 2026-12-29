//! Product-kind 2D tileset preview adapter supporting native `.tileset.ron`,
//! Tiled (`.tmj` / `.tiled.json`), and LDtk (`.ldtk` / `.ldtk.json`) sources.
//!
//! Dispatches strictly via `nara_asset::authoring_importer_primary_kind` and applies
//! the same bounds, grid validation, and scoped relative image path rules as Cook.

use nara_asset::{
    AssetPath, AssetPathScope, AssetRecord, AssetSourceKind, LDTK_IMPORTER, NpakEntryKind,
    ProjectAssetDatabase, TILED_IMPORTER, TILESET_IMPORTER, authoring_importer_primary_kind,
    tilemap::{MAX_TILESET_SOURCE_BYTES, TileSetAsset},
};
use nara_cook::import_2d::{
    MAX_SOURCE_BYTES, MapImportSemanticConfig, import_ldtk_json, import_tiled_json,
    resolve_image_path,
};
use nara_core::{AssetId, vfs::DirAssetSource};

use super::read_bytes;
use crate::PreviewError;

pub(super) fn load_tileset_product(
    source: &DirAssetSource,
    database: &ProjectAssetDatabase,
    scope: &AssetPathScope,
    product: nara_asset::AssetProductRef,
    cache: &mut super::ProductCache,
) -> Result<TileSetAsset, PreviewError> {
    let id = product.source_id();
    let record = database
        .record_for_stable_id(id)
        .ok_or_else(|| PreviewError::Tilemap(format!("tileset asset {id} is not registered")))?;
    let importer = record_importer(record);
    if authoring_importer_primary_kind(importer) != Some(NpakEntryKind::TileSet) {
        return Err(PreviewError::Tilemap(format!(
            "asset {id} at '{}' uses importer '{importer}', which does not produce a TileSet product",
            record.path()
        )));
    }
    let path = record.path();
    if matches!(importer, TILED_IMPORTER | LDTK_IMPORTER)
        && nara_cook::import_2d::HAS_SOURCE_IMPORTERS
    {
        use nara_asset::ResolveProduct;
        let project = nara_asset::source::ProjectAssetSource::new(source, database);
        let mut load = || -> anyhow::Result<_> {
            let set = cache
                .get(&project, database, scope, id)?
                .resolve_product(product, NpakEntryKind::TileSet)?;
            Ok(TileSetAsset::from_cooked(&set.bytes)?)
        };
        return load().map_err(|error| PreviewError::Tilemap(format!("{path}: {error}")));
    }
    if !product.is_primary() {
        return Err(PreviewError::Tilemap(format!("missing tileset {product}")));
    }
    let limit = if importer == TILESET_IMPORTER {
        MAX_TILESET_SOURCE_BYTES as u64
    } else {
        MAX_SOURCE_BYTES as u64
    };
    let bytes = read_bytes(source, path, limit, |error| PreviewError::ReadMaterial {
        path: path.to_string(),
        source: error,
    })?;
    let invalid = |error: nara_cook::import_2d::Import2dError| {
        PreviewError::Tilemap(format!("{path}: {error}"))
    };
    let resolve = |image: &str| {
        resolve_scoped_image_id(database, scope, path, image)
            .map_err(|error| PreviewError::Tilemap(format!("{path}: {error}")))
    };
    match importer {
        TILESET_IMPORTER => {
            let text = std::str::from_utf8(&bytes).map_err(|error| {
                PreviewError::Tilemap(format!("{path}: invalid UTF-8 in tileset source: {error}"))
            })?;
            TileSetAsset::from_ron(text)
                .map_err(|error| PreviewError::Tilemap(format!("{path}: {error}")))
        }
        TILED_IMPORTER => {
            let map = import_tiled_json(&bytes).map_err(invalid)?;
            let (set, image) = map.atlas().map_err(invalid)?;
            let config = record
                .meta()
                .map(MapImportSemanticConfig::from_meta)
                .transpose()
                .map_err(|error| PreviewError::Tilemap(format!("{path}: {error}")))?
                .unwrap_or_default();
            let map_paths = set
                .companion_map_paths()
                .map_err(invalid)?
                .with_overrides(&config.maps);
            let maps = map_paths.resolve_maps(&resolve)?;
            set.to_tileset_asset_with_maps(resolve(image)?, maps)
                .map_err(invalid)
        }
        LDTK_IMPORTER => {
            let project = import_ldtk_json(&bytes).map_err(invalid)?;
            let (set, image) = project.atlas().map_err(invalid)?;
            let config = record
                .meta()
                .map(MapImportSemanticConfig::from_meta)
                .transpose()
                .map_err(|error| PreviewError::Tilemap(format!("{path}: {error}")))?
                .unwrap_or_default();
            let map_paths = set
                .companion_map_paths()
                .map_err(invalid)?
                .with_overrides(&config.maps);
            let maps = map_paths.resolve_maps(&resolve)?;
            set.to_tileset_asset_with_maps(resolve(image)?, maps)
                .map_err(invalid)
        }
        _ => Err(PreviewError::Tilemap(format!(
            "{path}: unsupported TileSet importer '{importer}' for 2D preview"
        ))),
    }
}

fn record_importer(record: &AssetRecord) -> &str {
    if let Some(meta) = record.meta() {
        return meta.importer();
    }
    match record.source_kind() {
        AssetSourceKind::Image => nara_asset::IMAGE_IMPORTER,
        AssetSourceKind::Audio => nara_asset::AUDIO_IMPORTER,
        AssetSourceKind::Font => nara_asset::FONT_IMPORTER,
        AssetSourceKind::Scene => nara_asset::SCENE_IMPORTER,
        AssetSourceKind::Prefab => nara_asset::PREFAB_IMPORTER,
        AssetSourceKind::Other(importer) => importer.as_str(),
        AssetSourceKind::Unknown => "",
    }
}

fn resolve_scoped_image_id(
    database: &ProjectAssetDatabase,
    scope: &AssetPathScope,
    entry_path: &nara_asset::AssetSourcePath,
    relative_image: &str,
) -> Result<AssetId, String> {
    let entry = scope
        .relative_path(entry_path)
        .ok_or_else(|| format!("tileset source '{entry_path}' is outside the asset root"))?;
    let image = resolve_image_path(entry, relative_image)?;
    let relative = AssetPath::new(image.as_str()).map_err(|error| error.to_string())?;
    let scoped = scope.resolve(&relative);
    let record = database
        .record_for_path(&scoped)
        .ok_or_else(|| format!("referenced tileset image '{scoped}' is not registered"))?;
    if record.source_kind() != &AssetSourceKind::Image {
        return Err(format!(
            "expected image at '{scoped}', found {}",
            record.source_kind()
        ));
    }
    Ok(record.stable_id())
}
