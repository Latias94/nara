//! Project adapters for sprite animation and tilemap sources.

use std::borrow::Cow;

use nara_asset::{
    ASEPRITE_EXTENSIONS, ASEPRITE_IMPORTER, AssetImporter, AssetProductRef, AssetSourcePath,
    IMAGE_IMPORTER, ImportContext, ImportError, ImportedBundle, ImportedProduct, ImporterRegistry,
    NpakEntryKind,
    fret::{FretAtlasAsset, FretAtlasPage, FretAtlasSprite},
    image::ImageExtent,
};
#[cfg(feature = "2d")]
use nara_asset::{LDTK_EXTENSIONS, LDTK_IMPORTER, TILED_EXTENSIONS, TILED_IMPORTER, cook::hash};
use nara_core::AssetId;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(feature = "2d"), allow(dead_code))]
pub(crate) enum CompanionImageRole {
    Albedo,
    NormalMap,
    LinearSurfaceMap,
}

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
        version: Cow::Borrowed("nara.aseprite.nsan-nuia.v1"),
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
        version: Cow::Borrowed("nara.tiled.ntls-nscn.v2+maps"),
        parse: |bytes| import_tiled_json(bytes).map(Source::Tiled),
    },
    #[cfg(feature = "2d")]
    Format {
        id: LDTK_IMPORTER,
        extensions: LDTK_EXTENSIONS,
        version: Cow::Borrowed("nara.ldtk.ntls-nscn.v2+maps"),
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
fn scene_column_fingerprint(columns: &[ComponentSchema]) -> hash::Hash {
    let mut hash = hash::Hasher::new();
    hash.update(b"nara.map-scene.columns.v1\0");
    for column in columns {
        hash.update(column.postcard_schema_hash().as_bytes());
    }
    hash.finalize()
}

impl Format {
    fn parse_entry(&self, entry: &str, bytes: &[u8]) -> Result<Source, Import2dError> {
        if let Some(nara_asset::SuffixClassification::Importer {
            suffix: suffix @ ("ase" | "aseprite" | "tmx"),
            ..
        }) = nara_asset::classify_authoring_filename(entry)
        {
            return Err(Import2dError::Unsupported(suffix));
        }
        (self.parse)(bytes)
    }

    #[cfg(feature = "2d")]
    fn with_scene_columns(mut self, fingerprint: hash::Hash) -> Self {
        if self.id != ASEPRITE_IMPORTER {
            self.version = format!("{}.{fingerprint}", self.version).into();
        }
        self
    }

    pub(crate) fn for_id(id: &str) -> Option<Self> {
        FORMATS.iter().find(|format| format.id == id).cloned()
    }

    pub(crate) fn companion_paths(
        self,
        bytes: &[u8],
        entry: &str,
        #[cfg(feature = "2d")] meta: Option<&nara_asset::AssetMeta>,
        #[cfg(not(feature = "2d"))] _meta: Option<&nara_asset::AssetMeta>,
    ) -> Result<Vec<(AssetSourcePath, CompanionImageRole)>, ImportError> {
        let source = self
            .parse_entry(entry, bytes)
            .map_err(ImportError::adapter)?;
        #[cfg_attr(not(feature = "2d"), allow(unused_mut))]
        let mut paths = vec![(source.image_path(entry)?, CompanionImageRole::Albedo)];
        #[cfg(feature = "2d")]
        {
            let config = meta
                .map(MapImportSemanticConfig::from_meta)
                .transpose()?
                .unwrap_or_default();
            let extra = match &source {
                Source::Aseprite(_, _) => super::TilesetCompanionMapPaths::default(),
                Source::Tiled(map) => map
                    .atlas()
                    .map_err(ImportError::adapter)?
                    .0
                    .companion_map_paths()
                    .map_err(ImportError::adapter)?
                    .with_overrides(&config.maps),
                Source::Ldtk(project) => project
                    .atlas()
                    .map_err(ImportError::adapter)?
                    .0
                    .companion_map_paths()
                    .map_err(ImportError::adapter)?
                    .with_overrides(&config.maps),
            };
            for (rel, role) in [
                (extra.normal_map.as_deref(), CompanionImageRole::NormalMap),
                (
                    extra.specular_roughness_map.as_deref(),
                    CompanionImageRole::LinearSurfaceMap,
                ),
                (
                    extra.mask_map.as_deref(),
                    CompanionImageRole::LinearSurfaceMap,
                ),
            ] {
                if let Some(rel) = rel {
                    let resolved =
                        super::resolve_image_path(entry, rel).map_err(ImportError::adapter)?;
                    if !paths.contains(&(resolved.clone(), role)) {
                        paths.push((resolved, role));
                    }
                }
            }
        }
        Ok(paths)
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
        let io = ctx.dependency_io().ok_or(ImportError::NoProjectSource)?;
        let source = self
            .parse_entry(io.entry_path(), bytes)
            .map_err(ImportError::adapter)?;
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
        #[cfg(feature = "2d")]
        let resolve_companion = |rel: &str| -> Result<AssetId, ImportError> {
            let map_path =
                super::resolve_image_path(io.entry_path(), rel).map_err(ImportError::adapter)?;
            // Fingerprint every companion image and its sidecar into NIC1.
            let map_meta = io
                .resolve_path_with_meta(map_path.as_str())
                .map_err(|source| ImportError::ResolveDependency {
                    path: map_path.to_string(),
                    source,
                })?;
            if map_meta.importer() != IMAGE_IMPORTER {
                return Err(ImportError::adapter(format!(
                    "expected image at '{map_path}', found {}",
                    map_meta.importer()
                )));
            }
            Ok(map_meta.id())
        };
        match source {
            Source::Aseprite(sheet, _) => animation(id, image, sheet),
            #[cfg(feature = "2d")]
            Source::Tiled(map) => {
                let config = MapImportSemanticConfig::from_meta(ctx.meta())?;
                let map_paths = map.tilesets[0]
                    .companion_map_paths()
                    .map_err(ImportError::adapter)?
                    .with_overrides(&config.maps);
                let maps = map_paths.resolve_maps(resolve_companion)?;
                map_bundle(
                    id,
                    map.tilesets[0]
                        .to_tileset_asset_with_maps(image, maps)
                        .map_err(ImportError::adapter)?,
                    tile_scene::lower_tiled_scene(id, &map, &config)?.scene,
                )
            }
            #[cfg(feature = "2d")]
            Source::Ldtk(project) => {
                let config = MapImportSemanticConfig::from_meta(ctx.meta())?;
                let map_paths = project.tilesets[0]
                    .companion_map_paths()
                    .map_err(ImportError::adapter)?
                    .with_overrides(&config.maps);
                let maps = map_paths.resolve_maps(resolve_companion)?;
                map_bundle(
                    id,
                    project.tilesets[0]
                        .to_tileset_asset_with_maps(image, maps)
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
    set: nara_asset::tilemap::TileSetAsset,
    scene: nara_scene::cook::CookedSceneOutput,
) -> Result<ImportedBundle, ImportError> {
    let bytes = set.encode_cooked().map_err(ImportError::adapter)?;
    let dependencies = set
        .image_dependencies()
        .into_iter()
        .map(AssetProductRef::primary)
        .collect();
    ImportedBundle::new(
        ImportedProduct::new(
            AssetProductRef::primary(id),
            NpakEntryKind::TileSet,
            bytes,
            dependencies,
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
            Self::Tiled(map) => map.atlas().map_err(ImportError::adapter)?.1,
            #[cfg(feature = "2d")]
            Self::Ldtk(project) => project.atlas().map_err(ImportError::adapter)?.1,
        };
        super::resolve_image_path(entry, image).map_err(ImportError::adapter)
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
    fn unsupported_sources_never_enter_the_json_parser() {
        let mut xml = quick_xml::Writer::new(Vec::new());
        xml.create_element("map").write_empty().unwrap();
        let map = xml.into_inner();
        for (id, path, bytes, expected) in [
            (ASEPRITE_IMPORTER, "art/HERO.ASE", &b"{}"[..], "ase"),
            (ASEPRITE_IMPORTER, "hero.aseprite", &b"{}"[..], "aseprite"),
            (TILED_IMPORTER, "level.tmx", map.as_slice(), "tmx"),
        ] {
            let format = Format::for_id(id).unwrap();
            let err = format.companion_paths(bytes, path, None).unwrap_err();
            assert!(matches!(err, ImportError::Adapter(source) if matches!(
                source.downcast_ref::<Import2dError>(), Some(Import2dError::Unsupported(suffix)) if *suffix == expected
            )));
        }
    }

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
