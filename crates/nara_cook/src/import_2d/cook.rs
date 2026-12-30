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
    ImportedLdtkProject, ImportedTiledMap, MapImportSemanticConfig, import_tiled_json, tile_scene,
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
}

const FORMATS: &[Format] = &[
    Format {
        id: ASEPRITE_IMPORTER,
        extensions: ASEPRITE_EXTENSIONS,
        version: Cow::Borrowed("nara.aseprite.nsan-nuia.v1"),
    },
    #[cfg(feature = "2d")]
    Format {
        id: TILED_IMPORTER,
        extensions: TILED_EXTENSIONS,
        version: Cow::Borrowed("nara.tiled.ntls-nscn.v2"),
    },
    #[cfg(feature = "2d")]
    Format {
        id: LDTK_IMPORTER,
        extensions: LDTK_EXTENSIONS,
        version: Cow::Borrowed("nara.ldtk.ntls-nscn.v2"),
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

    fn suffix(&self, entry: &str) -> Option<&'static str> {
        match nara_asset::classify_authoring_filename(entry) {
            Some(nara_asset::SuffixClassification::Importer {
                importer, suffix, ..
            }) if importer == self.id => Some(suffix),
            _ => None,
        }
    }

    fn parse_entry(
        &self,
        _entry: &str,
        bytes: &[u8],
        _read: &mut ExternalReader<'_>,
    ) -> Result<Source, Import2dError> {
        match self.id {
            ASEPRITE_IMPORTER => {
                let (sheet, image) = parse_sheet(bytes)?;
                Ok(Source::Aseprite(
                    sheet,
                    image.ok_or(Invalid("missing Aseprite meta.image"))?,
                ))
            }
            #[cfg(feature = "2d")]
            TILED_IMPORTER if self.suffix(_entry) == Some("tmx") => {
                super::tmx::parse_scoped(_entry, bytes, _read).map(Source::Tiled)
            }
            #[cfg(feature = "2d")]
            TILED_IMPORTER => import_tiled_json(bytes).map(Source::Tiled),
            #[cfg(feature = "2d")]
            LDTK_IMPORTER => {
                super::ldtk_external::parse_scoped(_entry, bytes, _read).map(Source::Ldtk)
            }
            _ => Err(Invalid("unknown 2D importer")),
        }
    }

    pub(crate) fn companion_paths(
        &self,
        bytes: &[u8],
        entry: &str,
        meta: Option<&nara_asset::AssetMeta>,
        read: &mut ExternalReader<'_>,
    ) -> Result<Vec<(AssetSourcePath, CompanionImageRole)>, ImportError> {
        if matches!(self.suffix(entry), Some("ase" | "aseprite")) {
            return Ok(vec![]);
        }
        let source = self
            .parse_entry(entry, bytes, read)
            .map_err(ImportError::adapter)?;
        let mut paths = Vec::new();
        let mut add = |rel: &str, role| -> Result<(), ImportError> {
            paths.push((
                super::resolve_image_path(entry, rel).map_err(ImportError::adapter)?,
                role,
            ));
            Ok(())
        };
        for (image, maps) in source.images(meta)? {
            add(image, CompanionImageRole::Albedo)?;
            if let Some(rel) = maps.normal_map {
                add(&rel, CompanionImageRole::NormalMap)?;
            }
            for rel in [maps.specular_roughness_map, maps.mask_map]
                .into_iter()
                .flatten()
            {
                add(&rel, CompanionImageRole::LinearSurfaceMap)?;
            }
        }
        Ok(paths)
    }
}

type ExternalReader<'a> = dyn FnMut(&str) -> Result<Vec<u8>, Import2dError> + 'a;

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
        Ok(self
            .products(bytes, ctx, super::PreviewSelection::All)?
            .bundle)
    }
}

enum Source {
    Aseprite(ImportedAsepriteSheet, String),
    #[cfg(feature = "2d")]
    Tiled(ImportedTiledMap),
    #[cfg(feature = "2d")]
    Ldtk(ImportedLdtkProject),
}

use super::{SourceProducts, TilesetCompanionMapPaths};
use nara_asset::ResolveProduct;

impl Source {
    fn images(
        &self,
        _meta: Option<&nara_asset::AssetMeta>,
    ) -> Result<Vec<(&str, TilesetCompanionMapPaths)>, ImportError> {
        #[cfg(feature = "2d")]
        let config = _meta
            .map(MapImportSemanticConfig::from_meta)
            .transpose()?
            .unwrap_or_default();
        match self {
            Self::Aseprite(_, image) => Ok(vec![(image, Default::default())]),
            #[cfg(feature = "2d")]
            Self::Tiled(map) => map
                .tilesets
                .iter()
                .map(|set| {
                    Ok((
                        set.image
                            .as_deref()
                            .ok_or_else(|| ImportError::adapter("missing Tiled tileset image"))?,
                        set.companion_map_paths()
                            .map_err(ImportError::adapter)?
                            .with_overrides(&config.maps),
                    ))
                })
                .collect(),
            #[cfg(feature = "2d")]
            Self::Ldtk(project) => project
                .tilesets
                .iter()
                .map(|set| {
                    Ok((
                        set.rel_path
                            .as_deref()
                            .ok_or_else(|| ImportError::adapter("missing LDtk tileset relPath"))?,
                        set.companion_map_paths()
                            .map_err(ImportError::adapter)?
                            .with_overrides(&config.maps),
                    ))
                })
                .collect(),
        }
    }
}

impl Format {
    pub(super) fn products(
        &self,
        bytes: &[u8],
        ctx: &ImportContext<'_>,
        _selection: super::PreviewSelection,
    ) -> Result<SourceProducts, ImportError> {
        let io = ctx.dependency_io().ok_or(ImportError::NoProjectSource)?;
        let entry = io.entry_path();
        let id = ctx.source_id();
        if matches!(self.suffix(entry), Some("ase" | "aseprite")) {
            #[cfg(feature = "2d")]
            return binary_animation(id, bytes);
            #[cfg(not(feature = "2d"))]
            return Err(ImportError::adapter(
                "binary Aseprite requires the 2d feature",
            ));
        }
        let source = self
            .parse_entry(entry, bytes, &mut |path| {
                io.read_path(path, MAX_SOURCE_BYTES)
                    .map_err(|source| Import2dError::Dependency {
                        path: path.into(),
                        source,
                    })
            })
            .map_err(ImportError::adapter)?;
        let resolve = |rel: &str| {
            let path = super::resolve_image_path(entry, rel).map_err(ImportError::adapter)?;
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
            Ok(meta.id())
        };
        match source {
            Source::Aseprite(sheet, image) => animation(
                id,
                AssetProductRef::primary(resolve(&image)?),
                sheet.sheet_size,
                sheet.animation,
                sheet
                    .frames
                    .into_iter()
                    .map(|frame| (frame.name, frame.uv_region)),
                vec![],
            ),
            #[cfg(feature = "2d")]
            map => map_bundle(id, &map, ctx.meta(), resolve, _selection),
        }
    }
}

#[cfg(feature = "2d")]
fn map_bundle(
    id: AssetId,
    source: &Source,
    meta: &nara_asset::AssetMeta,
    resolve: impl Fn(&str) -> Result<AssetId, ImportError>,
    selection: super::PreviewSelection,
) -> Result<SourceProducts, ImportError> {
    let config = MapImportSemanticConfig::from_meta(meta)?;
    let mut sets = Vec::new();
    let mut names = std::collections::BTreeMap::new();
    let mut remaining = super::MAX_ELEMENTS;
    for (index, (image, paths)) in source.images(Some(meta))?.into_iter().enumerate() {
        let image = resolve(image)?;
        let maps = paths.resolve_maps(&resolve)?;
        let (set, uid) = match source {
            Source::Tiled(map) => (
                map.tilesets[index].to_tileset_asset_with_maps(image, maps),
                None,
            ),
            Source::Ldtk(project) => (
                project.tilesets[index].to_tileset_asset_with_maps(image, maps),
                Some(project.tilesets[index].uid),
            ),
            Source::Aseprite(..) => unreachable!(),
        };
        let set = set.map_err(ImportError::adapter)?;
        remaining = remaining
            .checked_sub(set.tiles.len())
            .ok_or_else(|| ImportError::adapter("map exceeds tile definition budget"))?;
        let (key, name) = super::tileset_key(id, index, uid);
        if let Some(name) = name {
            names.insert(key, name);
        }
        sets.push((key, set));
    }
    if let Source::Ldtk(project) = source {
        tile_scene::attach_rules(project, &mut sets)?;
    }
    let scene = if selection == super::PreviewSelection::All {
        Some(
            match source {
                Source::Tiled(map) => tile_scene::lower_tiled_scene(id, map, &config)?,
                Source::Ldtk(project) => {
                    tile_scene::lower_ldtk_with_sets(id, project, &config, &sets)?
                }
                Source::Aseprite(..) => unreachable!(),
            }
            .scene,
        )
    } else {
        None
    };
    let mut products = sets.into_iter().map(|(key, set)| {
        Ok(ImportedProduct::new(
            key,
            NpakEntryKind::TileSet,
            set.encode_cooked().map_err(ImportError::adapter)?,
            set.image_dependencies()
                .into_iter()
                .map(AssetProductRef::primary)
                .collect(),
        ))
    });
    let primary = products
        .next()
        .ok_or_else(|| ImportError::adapter("missing map tileset"))??;
    let mut aux = products.collect::<Result<Vec<_>, ImportError>>()?;
    let Some(scene) = scene else {
        return Ok(SourceProducts {
            bundle: ImportedBundle::new(primary, aux)?,
            names,
        });
    };
    let key = AssetProductRef::named(id, "tilemap").ok_or(ImportError::EmptyProductName)?;
    names.insert(key, "tilemap".into());
    aux.push(ImportedProduct::new(
        key,
        NpakEntryKind::Scene,
        scene.bytes,
        scene.asset_dependencies,
    ));
    let bundle = ImportedBundle::new(primary, aux)?;
    for &dep in &bundle
        .resolve_product(key, NpakEntryKind::Scene)
        .map_err(ImportError::adapter)?
        .dependencies
    {
        bundle
            .resolve_product(dep, NpakEntryKind::TileSet)
            .map_err(ImportError::adapter)?;
    }
    Ok(SourceProducts { bundle, names })
}

#[cfg(feature = "2d")]
fn binary_animation(id: AssetId, bytes: &[u8]) -> Result<SourceProducts, ImportError> {
    use super::AsepriteLayerRole::*;
    use nara_asset::image::{
        ImageAsset,
        ImageColorSpace::{Linear, Srgb},
        ImageFlags, ImageFormat,
    };
    let (binary, atlas, animation_set) = pack_binary(bytes)?;
    let page = &atlas.albedo.pages[0];
    let size = [page.width, page.height];
    let frames = atlas
        .albedo
        .entries
        .into_iter()
        .map(|(name, entry)| (name, entry.uv_region));
    let mut images = vec![];
    for (role, name, mut pages, space) in [
        (Albedo, "sheet", atlas.albedo.pages, Srgb),
        (Normal, "sheet_normal", atlas.normal, Linear),
        (Emissive, "sheet_emissive", atlas.emissive, Srgb),
        (Mask, "sheet_mask", atlas.orm, Linear),
    ] {
        if !binary.frames[0].images.contains_key(&role) {
            continue;
        }
        let page = pages
            .pop()
            .ok_or_else(|| ImportError::adapter("missing atlas channel"))?;
        let mut image = ImageAsset::new(
            ImageExtent {
                width: page.width,
                height: page.height,
            },
            ImageFormat::Rgba8,
            space,
            page.rgba,
        )
        .map_err(ImportError::adapter)?;
        if role == Normal {
            image = image.with_flags(ImageFlags::NORMAL_MAP);
        }
        images.push((name, image.encode_cooked().map_err(ImportError::adapter)?));
    }
    animation(
        id,
        AssetProductRef::named(id, "sheet").ok_or(ImportError::EmptyProductName)?,
        size,
        animation_set,
        frames,
        images,
    )
}

fn animation(
    id: AssetId,
    image: AssetProductRef,
    [width, height]: [u32; 2],
    animation: nara_sprite_anim::SpriteAnimationSet,
    frames: impl Iterator<Item = (String, nara_sprite_anim::TextureRegion)>,
    images: Vec<(&str, Vec<u8>)>,
) -> Result<SourceProducts, ImportError> {
    let page = FretAtlasPage {
        image,
        size: ImageExtent { width, height },
    };
    let sprites = frames
        .map(|(name, region)| {
            let min = region.min;
            let max = region.max();
            (
                name,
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
    let mut names = std::collections::BTreeMap::from([(atlas_ref, "atlas".into())]);
    let mut aux = vec![ImportedProduct::new(
        atlas_ref,
        NpakEntryKind::FretAtlas,
        atlas,
        vec![image],
    )];
    let mut deps = vec![image, atlas_ref];
    for (name, bytes) in images {
        let key = AssetProductRef::named(id, name).ok_or(ImportError::EmptyProductName)?;
        names.insert(key, name.into());
        if key != image {
            deps.push(key);
        }
        aux.push(ImportedProduct::new(
            key,
            NpakEntryKind::Image,
            bytes,
            vec![],
        ));
    }
    let bundle = ImportedBundle::new(
        ImportedProduct::new(
            AssetProductRef::primary(id),
            NpakEntryKind::SpriteAnimation,
            animation.encode_cooked().map_err(ImportError::adapter)?,
            deps,
        ),
        aux,
    )?;
    if image.source_id() == id {
        bundle
            .resolve_product(image, NpakEntryKind::Image)
            .map_err(ImportError::adapter)?;
    }
    Ok(SourceProducts { bundle, names })
}

#[cfg(feature = "2d")]
pub(super) fn pack_binary(
    bytes: &[u8],
) -> Result<
    (
        super::ImportedAsepriteBinary,
        crate::sprite_atlas::PackedPbrSpriteAtlas,
        nara_sprite_anim::SpriteAnimationSet,
    ),
    ImportError,
> {
    let binary = super::import_aseprite_binary(bytes).map_err(ImportError::adapter)?;
    let (atlas, animation_set) = binary
        .pack_atlas(crate::sprite_atlas::SpriteAtlasPackConfig {
            max_page_width: crate::sprite_atlas::MAX_ATLAS_PAGE_SIDE,
            max_page_height: crate::sprite_atlas::MAX_ATLAS_PAGE_SIDE,
            power_of_two: false,
            ..Default::default()
        })
        .map_err(ImportError::adapter)?;
    Ok((binary, atlas, animation_set))
}
#[cfg(all(test, feature = "2d"))]
mod tests {
    use nara_asset::cook::ImportCacheKey;
    use nara_reflect::{ComponentSchemaVersion, Schema};
    use nara_scene::spatial::Transform;

    use super::*;

    #[test]
    fn embedded_sheets_have_no_external_companions() {
        for path in ["art/HERO.ASE", "hero.aseprite"] {
            assert!(
                Format::for_id(ASEPRITE_IMPORTER)
                    .unwrap()
                    .companion_paths(&[], path, None, &mut |_| panic!())
                    .unwrap()
                    .is_empty()
            );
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
