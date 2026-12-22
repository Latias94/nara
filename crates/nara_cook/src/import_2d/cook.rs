//! Project adapters. SpriteAnimatorSource and TilemapSource select the animation
//! and tileset by source UUID, so these products must remain primary.

use std::borrow::Cow;

use nara_asset::{
    ASEPRITE_EXTENSIONS, ASEPRITE_IMPORTER, AssetImporter, AssetProductRef, AssetSourcePath,
    IMAGE_IMPORTER, ImportContext, ImportError, ImportedBundle, ImportedProduct, ImporterRegistry,
    NpakEntryKind,
    fret::{FretAtlasAsset, FretAtlasPage, FretAtlasSprite},
    image::ImageExtent,
};
#[cfg(feature = "2d")]
use nara_asset::{LDTK_EXTENSIONS, LDTK_IMPORTER, TILED_EXTENSIONS, TILED_IMPORTER};
use nara_core::{AssetId, vfs::VfsPath};
#[cfg(feature = "2d")]
use nara_reflect::ComponentSchema;

use super::{
    Import2dError, ImportedAsepriteSheet, Invalid, MAX_SOURCE_BYTES, aseprite::parse_sheet,
};
#[cfg(feature = "2d")]
use super::{
    ImportedLdtkProject, ImportedTiledMap, MapImportSemanticConfig, import_ldtk_json,
    import_tiled_json, tile_scene,
};

#[derive(Clone)]
pub(crate) struct Format {
    id: &'static str,
    extensions: &'static [&'static str],
    version: Cow<'static, str>,
    parse: fn(&[u8]) -> Result<Source, Import2dError>,
}

const FORMATS: &[Format] = &[
    Format {
        id: ASEPRITE_IMPORTER,
        extensions: ASEPRITE_EXTENSIONS,
        version: Cow::Borrowed("nara.aseprite.nsan-nuia.v3"),
        parse: |bytes| {
            let (sheet, image) = parse_sheet(bytes)?;
            Ok(Source::Aseprite(
                sheet,
                image.ok_or(Invalid("missing Aseprite meta.image"))?,
            ))
        },
    },
    #[cfg(feature = "2d")]
    Format {
        id: TILED_IMPORTER,
        extensions: TILED_EXTENSIONS,
        version: Cow::Borrowed("nara.tiled.ntls-nscn.v6"),
        parse: |bytes| import_tiled_json(bytes).map(Source::Tiled),
    },
    #[cfg(feature = "2d")]
    Format {
        id: LDTK_IMPORTER,
        extensions: LDTK_EXTENSIONS,
        version: Cow::Borrowed("nara.ldtk.ntls-nscn.v4"),
        parse: |bytes| import_ldtk_json(bytes).map(Source::Ldtk),
    },
];

pub(crate) fn register(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    #[cfg(feature = "2d")]
    let columns = tile_scene::scene_column_schemas().map_err(ImportError::adapter)?;
    #[cfg(feature = "2d")]
    let fingerprint = scene_column_fingerprint(&columns);
    for format in FORMATS.iter().cloned() {
        #[cfg(feature = "2d")]
        let format = format.with_scene_columns(fingerprint);
        registry.register(format)?;
    }
    Ok(())
}

#[cfg(feature = "2d")]
fn scene_column_fingerprint(columns: &[ComponentSchema]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    hash.update(b"nara.map-scene.columns.v1\0");
    for column in columns {
        hash.update(column.postcard_schema_hash().as_bytes());
    }
    hash.finalize()
}

impl Format {
    #[cfg(feature = "2d")]
    fn with_scene_columns(mut self, fingerprint: blake3::Hash) -> Self {
        if self.id != ASEPRITE_IMPORTER {
            self.version = format!("{}.{fingerprint}", self.version).into();
        }
        self
    }

    pub(crate) fn for_id(id: &str) -> Option<Self> {
        FORMATS.iter().find(|format| format.id == id).cloned()
    }

    pub(crate) fn companion(
        self,
        bytes: &[u8],
        entry: &str,
    ) -> Result<AssetSourcePath, ImportError> {
        (self.parse)(bytes)
            .map_err(ImportError::adapter)?
            .image_path(entry)
    }
}

impl AssetImporter for Format {
    fn id(&self) -> &str {
        self.id
    }
    fn extensions(&self) -> &[&str] {
        self.extensions
    }
    fn version(&self) -> &str {
        &self.version
    }
    fn source_limit(&self) -> usize {
        if self.id == ASEPRITE_IMPORTER {
            nara_sprite_anim::MAX_SPRITE_ANIMATION_SOURCE_BYTES
        } else {
            MAX_SOURCE_BYTES
        }
    }

    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        let source = (self.parse)(bytes).map_err(ImportError::adapter)?;
        let io = ctx.dependency_io().ok_or(ImportError::NoProjectSource)?;
        let path = source.image_path(io.entry_path())?;
        // One verified lookup fingerprints both the sidecar and the image for NIC1.
        let meta = io.resolve_path_with_meta(path.as_str()).map_err(|source| {
            ImportError::ResolveDependency {
                path: path.to_string(),
                source,
            }
        })?;
        if meta.importer() != IMAGE_IMPORTER {
            return Err(ImportError::adapter(format!(
                "expected image at '{path}', found {}",
                meta.importer()
            )));
        }
        let id = ctx.source_id();
        let image = meta.id();
        match source {
            Source::Aseprite(sheet, _) => animation(id, image, sheet),
            #[cfg(feature = "2d")]
            Source::Tiled(map) => {
                let config = MapImportSemanticConfig::from_meta(ctx.meta())?;
                map_bundle(
                    id,
                    image,
                    map.tilesets[0]
                        .to_tileset_asset(image)
                        .map_err(ImportError::adapter)?,
                    tile_scene::lower_tiled_scene(id, &map, &config)?.scene,
                )
            }
            #[cfg(feature = "2d")]
            Source::Ldtk(project) => {
                let config = MapImportSemanticConfig::from_meta(ctx.meta())?;
                map_bundle(
                    id,
                    image,
                    project.tilesets[0]
                        .to_tileset_asset(image)
                        .map_err(ImportError::adapter)?,
                    tile_scene::lower_ldtk_scene(id, &project, &config)?.scene,
                )
            }
        }
    }
}

#[cfg(feature = "2d")]
fn map_bundle(
    id: AssetId,
    image: AssetId,
    set: nara_asset::tilemap::TileSetAsset,
    scene: nara_scene::cook::CookedSceneOutput,
) -> Result<ImportedBundle, ImportError> {
    let bytes = set.encode_cooked().map_err(ImportError::adapter)?;
    ImportedBundle::new(
        ImportedProduct::new(
            AssetProductRef::primary(id),
            NpakEntryKind::TileSet,
            bytes,
            vec![AssetProductRef::primary(image)],
        ),
        vec![ImportedProduct::new(
            AssetProductRef::named(id, "tilemap").ok_or(ImportError::EmptyProductName)?,
            NpakEntryKind::Scene,
            scene.bytes,
            scene.asset_dependencies,
        )],
    )
}

enum Source {
    Aseprite(ImportedAsepriteSheet, String),
    #[cfg(feature = "2d")]
    Tiled(ImportedTiledMap),
    #[cfg(feature = "2d")]
    Ldtk(ImportedLdtkProject),
}

impl Source {
    fn image_path(&self, entry: &str) -> Result<AssetSourcePath, ImportError> {
        // TilemapSource can address only a primary TileSet. Never silently
        // remap GIDs from unrelated atlases into the first tileset.
        let image = match self {
            Self::Aseprite(_, image) => image.as_str(),
            #[cfg(feature = "2d")]
            Self::Tiled(map) => {
                let [set] = map.tilesets.as_slice() else {
                    return Err(ImportError::adapter(
                        "Tiled Cook requires one embedded atlas tileset",
                    ));
                };
                set.image
                    .as_deref()
                    .ok_or_else(|| ImportError::adapter("missing Tiled tileset image"))?
            }
            #[cfg(feature = "2d")]
            Self::Ldtk(project) => {
                let [set] = project.tilesets.as_slice() else {
                    return Err(ImportError::adapter("LDtk Cook requires one atlas tileset"));
                };
                set.rel_path
                    .as_deref()
                    .ok_or_else(|| ImportError::adapter("missing LDtk tileset relPath"))?
            }
        };
        let invalid =
            || ImportError::adapter(format!("invalid or out-of-root image path '{image}'"));
        let parent = entry.rsplit_once('/').map_or("", |(parent, _)| parent);
        let mut parts: Vec<_> = parent.split_terminator('/').collect();
        for part in image.split('/') {
            match part {
                "." => {}
                ".." => {
                    parts.pop().ok_or_else(invalid)?;
                }
                _ => {
                    VfsPath::new(part).map_err(|_| invalid())?;
                    parts.push(part);
                }
            }
        }
        AssetSourcePath::new(parts.join("/")).map_err(|_| invalid())
    }
}

fn animation(
    id: AssetId,
    image: AssetId,
    sheet: ImportedAsepriteSheet,
) -> Result<ImportedBundle, ImportError> {
    let [width, height] = sheet.sheet_size;
    let image = AssetProductRef::primary(image);
    let page = FretAtlasPage {
        image,
        size: ImageExtent { width, height },
    };
    let sprites = sheet
        .frames
        .into_iter()
        .map(|frame| {
            let min = frame.uv_region.min;
            let max = frame.uv_region.max();
            (
                frame.name,
                FretAtlasSprite {
                    page: 0,
                    uv: [min.x, min.y, max.x, max.y],
                    nine_slice: None,
                },
            )
        })
        .collect();
    let atlas = FretAtlasAsset::new(vec![page], sprites)
        .and_then(|atlas| atlas.encode_cooked())
        .map_err(ImportError::adapter)?;
    let atlas_ref = AssetProductRef::named(id, "atlas").ok_or(ImportError::EmptyProductName)?;
    ImportedBundle::new(
        ImportedProduct::new(
            AssetProductRef::primary(id),
            NpakEntryKind::SpriteAnimation,
            sheet
                .animation
                .encode_cooked()
                .map_err(ImportError::adapter)?,
            vec![image, atlas_ref],
        ),
        vec![ImportedProduct::new(
            atlas_ref,
            NpakEntryKind::FretAtlas,
            atlas,
            vec![image],
        )],
    )
}

#[cfg(all(test, feature = "2d"))]
mod tests {
    use nara_asset::cook::ImportCacheKey;
    use nara_reflect::{ComponentSchemaVersion, Schema};
    use nara_scene::spatial::Transform;

    use super::*;

    #[test]
    fn scene_schema_changes_rekey_tiled_and_ldtk_bundles_only() {
        let mut registry = ImporterRegistry::default();
        register(&mut registry).unwrap();
        let mut columns = tile_scene::scene_column_schemas().unwrap();
        let current = scene_column_fingerprint(&columns);
        let transform = columns
            .iter_mut()
            .find(|schema| schema.id().as_str() == Transform::COMPONENT_ID)
            .unwrap();
        *transform = ComponentSchema::new(
            transform.id().clone(),
            "Transform",
            ComponentSchemaVersion(2),
        )
        .with_fields(transform.fields().iter().cloned())
        .with_postcard_codec();
        let changed = scene_column_fingerprint(&columns);
        for format in FORMATS.iter().cloned() {
            let importer = registry.get(format.id).unwrap();
            let original = format.clone().with_scene_columns(current);
            assert_eq!(importer.version(), original.version());
            let updated = format.with_scene_columns(changed);
            let key = |version| ImportCacheKey::new(b"map source", b"map sidecar", version, "host");
            assert_eq!(
                key(importer.version()) != key(updated.version()),
                importer.id() != ASEPRITE_IMPORTER
            );
        }
    }
}
