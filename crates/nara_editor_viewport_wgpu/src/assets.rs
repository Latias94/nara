use std::{
    collections::{HashMap, hash_map::Entry},
    io::{self, Read as _},
    path::PathBuf,
    sync::Arc,
};

use nara_asset::tilemap::TileSetAsset;
use nara_asset::{
    AssetMeta, AssetPathScope, AssetProductRef, AssetRecord, AssetSourceKind, AssetSourcePath,
    IMAGE_IMPORTER, NpakEntryKind, ProjectAssetDatabase, SuffixClassification,
    classify_authoring_filename,
    image::{ImageAsset, ImageColorSpace, ImageContentHash, MAX_PNG_BYTES, decode_image_source},
    source::SourceDirectory,
};
use nara_core::{
    AssetId, EntityUuid,
    vfs::{DirAssetSource, VfsPath},
};
use nara_render_2d::material::{Material2dAsset, ShaderMaterial2d};
use nara_render_data::{LightSurface2d, LocalLightOptics2d};
use nara_scene::authoring::{SceneDocument, SpriteSource};
use nara_scene::components::{Mesh3d, ModelScene3dSource, SkyboxSource, StandardMaterial};
use nara_scene::components::{
    SceneAssetLinks, Sprite3dSource, SpriteAnimatorSource, TilemapSource,
};
use nara_sprite_anim::{MAX_SPRITE_ANIMATION_SOURCE_BYTES, SpriteAnimationSet};

use super::{
    PreviewError, ViewportImageDecodeError, ViewportKtx2DecodeError, ViewportMaterialError,
    scene::typed,
};

mod ktx2;
mod model;
mod tilemap_products;
pub use ktx2::Ktx2DecodeError;
#[cfg(test)]
pub(crate) use ktx2::encode_test_ktx2;
pub use model::{CollisionModels, model_thumbnail};
pub(super) use model::{PreparedModel, Surfaces};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewImageKind {
    Raster,
    Ktx2,
}

fn classify_preview_image(path: &str) -> Option<PreviewImageKind> {
    match classify_authoring_filename(path) {
        Some(SuffixClassification::Importer {
            importer: IMAGE_IMPORTER,
            primary_kind: Some(NpakEntryKind::Image),
            suffix: "png" | "jpg" | "jpeg" | "webp",
            ..
        }) => Some(PreviewImageKind::Raster),
        Some(SuffixClassification::UnsupportedDiscovery { suffix: "ktx2" }) => {
            Some(PreviewImageKind::Ktx2)
        }
        _ => None,
    }
}

pub fn supports_image(path: &str) -> bool {
    classify_preview_image(path).is_some()
}

fn image_byte_limit(path: &str) -> usize {
    match classify_preview_image(path) {
        Some(PreviewImageKind::Ktx2) => ktx2::MAX_KTX2_BYTES,
        _ => MAX_PNG_BYTES,
    }
}

/// Decodes raw preview image bytes (PNG, JPEG, WebP, or KTX2) for thumbnail generation.
pub fn decode_thumbnail_image(path: &str, bytes: &[u8]) -> Result<ImageAsset, io::Error> {
    let image = match classify_preview_image(path) {
        Some(PreviewImageKind::Raster) => {
            ImageAsset::from_encoded(bytes, ImageColorSpace::Srgb).map_err(io::Error::other)?
        }
        Some(PreviewImageKind::Ktx2) => ktx2::decode_ktx2(bytes, None).map_err(io::Error::other)?,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported image preview format: {path}"),
            ));
        }
    };
    image.materialize_base_rgba8().map_err(io::Error::other)
}

const MAX_MATERIAL_BYTES: u64 = 64 * 1024;
const MAX_SHADER_BYTES: u64 = 1024 * 1024;

/// Immutable preview inputs resolved against one project index and prepared without a GPU.
#[derive(Clone, Default)]
pub struct PreviewAssets {
    pub(super) surfaces: Surfaces,
    pub(super) models: HashMap<AssetProductRef, Arc<PreparedModel>>,
    pub(super) errors: std::collections::BTreeMap<AssetProductRef, Arc<PreviewError>>,
    pub(super) tilemap_errors: std::collections::BTreeMap<EntityUuid, Arc<PreviewError>>,
    pub(crate) root: Option<PathBuf>,
    pub(crate) flipbooks: HashMap<AssetId, SpriteAnimationSet>,
    flipbook_paths: HashMap<AssetId, AssetSourcePath>,
    pub(crate) tilesets: HashMap<AssetProductRef, TileSetAsset>,
    pub(crate) images: HashMap<AssetId, ImageAsset>,
    pub(crate) materials: HashMap<AssetId, PreparedMaterial>,
}

#[derive(Clone)]
pub(crate) struct PreparedMaterial {
    source: Material2dAsset,
    shader_path: AssetSourcePath,
    shader_input: blake3::Hash,
    shader_meta: AssetMeta,
    dependencies: Option<nara_asset::DependencyManifest>,
    pub(crate) binding: ShaderMaterial2d,
}

impl PreparedMaterial {
    fn load(
        material: Material2dAsset,
        source: &DirAssetSource,
        database: &ProjectAssetDatabase,
        scope: &AssetPathScope,
        cached: Option<&Self>,
    ) -> Result<Self, PreviewError> {
        let shader_id = material.shader();
        let meta_error = || PreviewError::MaterialSource {
            id: shader_id,
            importer: nara_asset::SHADER_2D_IMPORTER,
        };
        let record = database
            .record_for_stable_id(shader_id)
            .ok_or_else(meta_error)?;
        let shader_path = record.path();
        let meta = record
            .meta()
            .filter(|m| m.importer() == nara_asset::SHADER_2D_IMPORTER)
            .ok_or_else(meta_error)?;
        let project = nara_asset::source::ProjectAssetSource::new(source, database);
        let context = nara_asset::ImportContext::new(meta, "development")
            .with_project_source(&project, scope.clone());
        let read_error = |source| PreviewError::ReadMaterial {
            path: shader_path.to_string(),
            source,
        };
        let bytes = read_bytes(source, shader_path, MAX_SHADER_BYTES, read_error)?;
        let shader_input = blake3::hash(&bytes);
        let cached = cached.filter(|old| old.source == material);
        if let Some(old) = cached
            && old.shader_path == *shader_path
            && old.shader_input == shader_input
            && old.shader_meta == *meta
            && old
                .dependencies
                .as_ref()
                .is_some_and(|deps| context.dependencies_match(deps))
        {
            return Ok(old.clone());
        }
        let import_error = |error| read_error(io::Error::other(error));
        let mut registry = nara_asset::ImporterRegistry::new();
        nara_render_2d::material::register_wesl_importers(&mut registry).map_err(import_error)?;
        let (bundle, dependencies) = registry
            .import_with_dependencies(&bytes, &context)
            .map_err(import_error)?;
        let shader = std::str::from_utf8(&bundle.primary().bytes)
            .map_err(|error| read_error(io::Error::other(error)))?;
        let binding = if let Some(old) =
            cached.filter(|old| old.binding.generation().shader().user_source() == shader)
        {
            old.binding.clone()
        } else {
            material.bind(shader).map_err(|source| {
                PreviewError::Material(Box::new(ViewportMaterialError {
                    path: shader_path.to_string(),
                    source,
                }))
            })?
        };
        Ok(Self {
            source: material,
            binding,
            shader_path: shader_path.clone(),
            shader_input,
            shader_meta: meta.clone(),
            dependencies,
        })
    }
}

impl PreviewAssets {
    /// Reads only the sources referenced by the expanded preview. Compatible unchanged material
    /// inputs reuse their validated generation across reloads.
    pub fn load(
        document: &SceneDocument,
        source: &DirAssetSource,
        database: &ProjectAssetDatabase,
        previous: &Self,
    ) -> Result<Self, PreviewError> {
        let manifest_path = source.root().join("nara.toml");
        let paths = if manifest_path.is_file() {
            let manifest = SourceDirectory::open_root(source.root())
                .and_then(|root| root.open_file("nara.toml"))
                .map_err(nara_manifest::ManifestReadError::from)
                .and_then(nara_manifest::read_toml::<nara_manifest::ProjectManifest>)
                .map_err(|error| {
                    PreviewError::AssetRoot(format!("{}: {error}", manifest_path.display()))
                })?;
            manifest.paths
        } else {
            nara_manifest::ProjectPaths::default()
        };
        let root = AssetSourcePath::new(paths.assets)
            .map_err(|error| PreviewError::AssetRoot(error.to_string()))?;
        Self::load_scoped(
            document,
            source,
            database,
            AssetPathScope::under(root),
            previous,
        )
    }

    pub fn load_scoped(
        document: &SceneDocument,
        source: &DirAssetSource,
        database: &ProjectAssetDatabase,
        scope: AssetPathScope,
        previous: &Self,
    ) -> Result<Self, PreviewError> {
        let mut assets = Self {
            root: Some(source.root().to_path_buf()),
            ..Self::default()
        };
        let same_root = previous.root == assets.root;
        let mut overrides = Vec::new();
        let mut image_products = Vec::new();
        // Strict sprite PNGs take precedence over consumers that can reuse stale images.
        // Within each policy, asset identity determines the first diagnostic.
        let mut strict = std::collections::BTreeSet::new();
        let mut skies = std::collections::BTreeSet::new();
        let mut maps = Vec::new();
        let mut flipbooks = std::collections::BTreeSet::new();
        for row in &document.entities {
            let spatial = typed::<Sprite3dSource>(row)?;
            let animator = typed::<SpriteAnimatorSource>(row)?;
            if let Some(sprite) = &spatial {
                image_products.extend(sprite.image);
                image_products.extend(sprite.normal_map);
            }
            if let Some((set, _)) =
                nara_sprite_anim::effective_flipbook_binding(animator.as_ref(), spatial.as_ref())
            {
                flipbooks.insert(set);
            }
            if let Some(sprite) = typed::<SpriteSource>(row)? {
                for key in sprite.image.into_iter().chain(sprite.normal_map) {
                    if key.is_primary() {
                        strict.insert(key.source_id());
                    } else {
                        image_products.push(key);
                    }
                }
            }
            if let Some(key) = typed::<SkyboxSource>(row)?.and_then(|sky| sky.image) {
                if key.is_primary() {
                    skies.insert(key);
                } else {
                    image_products.push(key);
                }
            }
            if let Some(map) = typed::<TilemapSource>(row)? {
                maps.push((row, map));
            }
        }
        let mut products = ProductCache::default();
        for id in flipbooks {
            let record = database.record_for_stable_id(id);
            let result = record
                .and_then(|row| Some((row.path(), row.meta()?.importer())))
                .ok_or(PreviewError::MaterialSource {
                    id,
                    importer: nara_asset::SPRITE_ANIMATION_IMPORTER,
                })
                .and_then(|(path, importer)| {
                    if importer == nara_asset::ASEPRITE_IMPORTER
                        && matches!(
                            classify_authoring_filename(path.as_str()),
                            Some(SuffixClassification::Importer {
                                suffix: "ase" | "aseprite",
                                ..
                            })
                        )
                        && nara_cook::import_2d::HAS_SOURCE_IMPORTERS
                    {
                        use nara_asset::ResolveProduct;
                        let project = nara_asset::source::ProjectAssetSource::new(source, database);
                        let mut import = || -> anyhow::Result<_> {
                            let product = products
                                .get(&project, database, &scope, id)?
                                .resolve_product(
                                    AssetProductRef::primary(id),
                                    NpakEntryKind::SpriteAnimation,
                                )?;
                            Ok(SpriteAnimationSet::from_cooked(&product.bytes)?)
                        };
                        return import().map_err(|error| PreviewError::ReadMaterial {
                            path: path.to_string(),
                            source: io::Error::other(error),
                        });
                    }
                    read_flipbook(source, path, importer, id)
                });
            let set = match result {
                Ok(set) => Some(set),
                Err(error) => {
                    let transient = matches!(&error, PreviewError::ReadMaterial { source, .. } if source.kind() != io::ErrorKind::NotFound);
                    assets
                        .errors
                        .insert(AssetProductRef::primary(id), Arc::new(error));
                    previous
                        .flipbooks
                        .get(&id)
                        .filter(|_| {
                            transient
                                && same_root
                                && previous.flipbook_paths.get(&id) == record.map(AssetRecord::path)
                        })
                        .cloned()
                }
            };
            if let (Some(set), Some(row)) = (set, record) {
                assets.flipbook_paths.insert(id, row.path().clone());
                assets.flipbooks.insert(id, set);
            }
        }
        for id in strict {
            load_sprite_image(
                &mut assets.images,
                &mut assets.errors,
                source,
                database,
                previous,
                same_root,
                id,
            )?;
        }
        for key in skies {
            let _ = load_image_diagnostic_fallback(
                &mut assets.images,
                &mut assets.errors,
                source,
                database,
                previous,
                same_root,
                key.source_id(),
            );
        }
        maps.sort_unstable_by_key(|(_, map)| map.tileset);
        for (_, map) in &maps {
            let tileset_key = map.tileset;
            if !assets.tilesets.contains_key(&map.tileset)
                && !assets.errors.contains_key(&tileset_key)
            {
                match tilemap_products::load_tileset_product(
                    source,
                    database,
                    &scope,
                    map.tileset,
                    &mut products,
                ) {
                    Ok(set) => {
                        let mut first_error = None;
                        for image_id in set.image_dependencies() {
                            if let Err(error) = load_image_diagnostic_fallback(
                                &mut assets.images,
                                &mut assets.errors,
                                source,
                                database,
                                previous,
                                same_root,
                                image_id,
                            ) && first_error.is_none()
                            {
                                first_error = Some(error);
                            }
                        }
                        if let Some(error) = first_error {
                            assets
                                .errors
                                .entry(tileset_key)
                                .or_insert_with(|| Arc::new(error));
                        } else {
                            assets.tilesets.insert(map.tileset, set);
                        }
                    }
                    Err(error) => {
                        assets.errors.insert(tileset_key, Arc::new(error));
                    }
                }
            }
        }
        // Install cached sets only after every valid set has loaded its backing image.
        for (row, map) in maps {
            if !assets.tilesets.contains_key(&map.tileset) {
                retain_cached_tileset(
                    &mut assets.tilesets,
                    &mut assets.images,
                    previous,
                    same_root,
                    map.tileset,
                );
            }
            if let Some(set) = assets.tilesets.get(&map.tileset)
                && let Err(error) = map
                    .validate()
                    .and_then(|()| map.validate_tile_indices(set.tiles.len()))
            {
                assets.tilemap_errors.insert(
                    row.id,
                    Arc::new(PreviewError::Tilemap(format!(
                        "entity '{}' ({}): {error}",
                        row.name, row.id
                    ))),
                );
            }
        }
        for row in &document.entities {
            let mut image_link = |_, product, _| image_products.push(product);
            if let Some(optics) = typed::<LocalLightOptics2d>(row)? {
                optics.visit_asset_links(&mut image_link);
            }
            if let Some(surface) = typed::<LightSurface2d>(row)? {
                surface.visit_asset_links(&mut image_link);
            }
            if let Some(settings) = typed::<nara_render_data::AtmosphereSettings>(row)? {
                image_products.extend(
                    settings
                        .lut
                        .as_ref()
                        .and_then(|lut| lut.image().product_ref()),
                );
            }
            if let Some(settings) = typed::<nara_render_data::ColorGradingSettings>(row)? {
                image_products.extend(settings.lut_products().into_iter().flatten());
            }
            if let Some(model) = typed::<ModelScene3dSource>(row)? {
                let key = model.model;
                overrides.extend(model.material);
                if !assets.models.contains_key(&key) && !assets.errors.contains_key(&key) {
                    let cached = previous.models.get(&key).filter(|_| same_root);
                    match PreparedModel::load(key, source, database, &scope, cached) {
                        Ok(prepared) => {
                            assets.models.insert(key, prepared);
                        }
                        Err(source) => {
                            assets
                                .errors
                                .insert(key, Arc::new(PreviewError::Model { model: key, source }));
                            if let Some(previous) = cached {
                                assets.models.insert(key, previous.clone());
                            }
                        }
                    }
                }
            }
            if let Some(mesh) = typed::<Mesh3d>(row)?
                && let Some(key) = mesh.0.product_ref()
            {
                let primary = AssetProductRef::primary(key.source_id());
                if !assets.models.contains_key(&primary)
                    && !assets.errors.contains_key(&primary)
                    && !assets.errors.contains_key(&key)
                {
                    let cached = previous.models.get(&primary).filter(|_| same_root);
                    match PreparedModel::load(primary, source, database, &scope, cached) {
                        Ok(prepared) => {
                            assets.models.insert(primary, prepared);
                        }
                        Err(source) => {
                            assets
                                .errors
                                .insert(key, Arc::new(PreviewError::Model { model: key, source }));
                            if let Some(previous) = cached {
                                assets.models.insert(primary, previous.clone());
                            }
                        }
                    }
                }
            }
            if let Some(material) = typed::<StandardMaterial>(row)?
                && let Some(key) = material.0.product_ref()
            {
                overrides.push(key);
            }
            let Some(sprite) = typed::<SpriteSource>(row)? else {
                continue;
            };
            if let Some(id) = sprite.material
                && let Entry::Vacant(entry) = assets.materials.entry(id)
            {
                let path = material_path(database, id, nara_asset::MATERIAL_2D_IMPORTER)?;
                let text = read_text(source, path, MAX_MATERIAL_BYTES)?;
                let material = Material2dAsset::from_ron(&text).map_err(|source| {
                    PreviewError::Material(Box::new(ViewportMaterialError {
                        path: path.to_string(),
                        source,
                    }))
                })?;
                image_products.extend(
                    material
                        .data()
                        .textures()
                        .values()
                        .copied()
                        .map(AssetProductRef::primary),
                );
                entry.insert(PreparedMaterial::load(
                    material,
                    source,
                    database,
                    &scope,
                    previous.materials.get(&id).filter(|_| same_root),
                )?);
            }
        }
        assets.resolve_surfaces(
            source,
            database,
            &scope,
            same_root.then_some(previous),
            overrides,
            (image_products, products),
        );
        Ok(assets)
    }

    pub fn diagnostics(&self) -> impl Iterator<Item = &PreviewError> {
        self.errors
            .values()
            .chain(self.tilemap_errors.values())
            .map(Arc::as_ref)
    }

    pub fn needs_retry(&self) -> bool {
        self.diagnostics().any(|error| {
            if nara_asset::watch::is_transient_reload_error(error) {
                return true;
            }
            let PreviewError::Model { source, .. } = error else {
                return false;
            };
            source
                .chain()
                .filter_map(|cause| cause.downcast_ref::<io::Error>())
                .any(|error| {
                    matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::NotFound
                            | io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::TimedOut
                    )
                })
        })
    }

    pub fn has_model(&self, key: AssetProductRef) -> bool {
        self.models.contains_key(&key)
    }

    pub fn tileset(&self, id: AssetProductRef) -> Option<&TileSetAsset> {
        self.tilesets.get(&id)
    }

    pub fn product_image_hash(&self, key: AssetProductRef) -> Option<ImageContentHash> {
        self.surfaces
            .images
            .get(&key)
            .map(ImageAsset::content_hash)
            .or_else(|| {
                self.images
                    .get(&key.source_id())
                    .filter(|_| key.is_primary())
                    .map(ImageAsset::content_hash)
            })
    }

    pub fn image_hash(&self, id: AssetId) -> Option<ImageContentHash> {
        Some(self.images.get(&id)?.content_hash())
    }

    pub fn material(&self, id: AssetId) -> Option<&ShaderMaterial2d> {
        Some(&self.materials.get(&id)?.binding)
    }

    /// Compares rendered inputs. A source move with identical content does not require a draw.
    pub fn same_content(&self, other: &Self) -> bool {
        self.root == other.root
            && self.flipbook_paths == other.flipbook_paths
            && self.flipbooks == other.flipbooks
            && self.surfaces.same_content(&other.surfaces)
            && self.models.len() == other.models.len()
            && self.models.iter().all(|(key, model)| {
                other
                    .models
                    .get(key)
                    .is_some_and(|other| Arc::ptr_eq(model, other))
            })
            && self
                .errors
                .iter()
                .map(|(key, error)| (key, error.to_string()))
                .eq(other
                    .errors
                    .iter()
                    .map(|(key, error)| (key, error.to_string())))
            && self
                .tilemap_errors
                .iter()
                .map(|(key, error)| (key, error.to_string()))
                .eq(other
                    .tilemap_errors
                    .iter()
                    .map(|(key, error)| (key, error.to_string())))
            && self.tilesets == other.tilesets
            && self.images.len() == other.images.len()
            && self.materials.len() == other.materials.len()
            && self
                .images
                .iter()
                .all(|(&id, asset)| other.image_hash(id) == Some(asset.content_hash()))
            && self
                .materials
                .iter()
                .all(|(&id, asset)| other.material(id) == Some(&asset.binding))
    }
}

fn reuse_cached_image(
    previous: &PreviewAssets,
    same_root: bool,
    id: AssetId,
    image: ImageAsset,
) -> ImageAsset {
    previous
        .images
        .get(&id)
        .filter(|cached| same_root && cached.content_hash() == image.content_hash())
        .cloned()
        .unwrap_or(image)
}

fn retain_cached_tileset(
    tilesets: &mut HashMap<AssetProductRef, TileSetAsset>,
    images: &mut HashMap<AssetId, ImageAsset>,
    previous: &PreviewAssets,
    same_root: bool,
    id: AssetProductRef,
) {
    if !same_root {
        return;
    }
    let Some(prev_set) = previous.tilesets.get(&id) else {
        return;
    };
    let deps = prev_set.image_dependencies();
    if !deps.iter().all(|dep| previous.images.contains_key(dep)) {
        return;
    }
    for dep in deps {
        let prev_image = &previous.images[&dep];
        images.entry(dep).or_insert_with(|| prev_image.clone());
    }
    tilesets.insert(id, prev_set.clone());
}

fn load_sprite_image(
    images: &mut HashMap<AssetId, ImageAsset>,
    errors: &mut std::collections::BTreeMap<AssetProductRef, Arc<PreviewError>>,
    source: &DirAssetSource,
    database: &ProjectAssetDatabase,
    previous: &PreviewAssets,
    same_root: bool,
    id: AssetId,
) -> Result<(), PreviewError> {
    let key = AssetProductRef::primary(id);
    if images.contains_key(&id) || errors.contains_key(&key) {
        return Ok(());
    }
    let record = image_record(database, id)?;
    match classify_preview_image(record.path().as_str()) {
        Some(PreviewImageKind::Raster) => {
            let image = read_raster(source, record)?;
            let image = reuse_cached_image(previous, same_root, id, image);
            images.insert(id, image);
            Ok(())
        }
        Some(PreviewImageKind::Ktx2) => match read_ktx2(source, record) {
            Ok(image) => {
                let image = reuse_cached_image(previous, same_root, id, image);
                images.insert(id, image);
                Ok(())
            }
            Err(error) => {
                errors.insert(key, Arc::new(error));
                if same_root && let Some(cached) = previous.images.get(&id) {
                    images.insert(id, cached.clone());
                }
                Ok(())
            }
        },
        None => Err(PreviewError::UnsupportedImage(record.path().to_string())),
    }
}

/// Loads a tileset backing image (PNG, JPEG, WebP, or KTX2), keeping the last valid image and
/// recording a structured diagnostic on failure.
fn load_image_diagnostic_fallback(
    images: &mut HashMap<AssetId, ImageAsset>,
    errors: &mut std::collections::BTreeMap<AssetProductRef, Arc<PreviewError>>,
    source: &DirAssetSource,
    database: &ProjectAssetDatabase,
    previous: &PreviewAssets,
    same_root: bool,
    id: AssetId,
) -> Result<(), PreviewError> {
    if images.contains_key(&id) {
        return Ok(());
    }
    let key = AssetProductRef::primary(id);
    if let Some(existing_error) = errors.get(&key) {
        return Err(PreviewError::Tilemap(existing_error.to_string()));
    }
    let result = image_record(database, id).and_then(|record| read_image_record(source, record));
    match result {
        Ok(image) => {
            let image = reuse_cached_image(previous, same_root, id, image);
            images.insert(id, image);
            Ok(())
        }
        Err(error) => {
            if same_root && let Some(cached) = previous.images.get(&id) {
                errors.insert(key, Arc::new(error));
                images.insert(id, cached.clone());
                Ok(())
            } else {
                let message = error.to_string();
                errors.insert(key, Arc::new(error));
                Err(PreviewError::Tilemap(message))
            }
        }
    }
}

fn image_record(
    database: &ProjectAssetDatabase,
    id: AssetId,
) -> Result<&AssetRecord, PreviewError> {
    let record = database
        .record_for_stable_id(id)
        .ok_or(PreviewError::MissingImageAsset { id })?;
    if record.source_kind() != &AssetSourceKind::Image {
        return Err(PreviewError::InvalidImageAssetKind {
            id,
            path: record.path().to_string(),
            kind: record.source_kind().clone(),
        });
    }
    if !supports_image(record.path().as_str()) {
        return Err(PreviewError::UnsupportedImage(record.path().to_string()));
    }
    Ok(record)
}

fn material_path<'a>(
    database: &'a ProjectAssetDatabase,
    id: AssetId,
    importer: &'static str,
) -> Result<&'a AssetSourcePath, PreviewError> {
    database
        .record_for_stable_id(id)
        .filter(|record| matches!(record.source_kind(), AssetSourceKind::Other(kind) if kind == importer))
        .map(AssetRecord::path)
        .ok_or(PreviewError::MaterialSource { id, importer })
}

/// Reads a bounded authoring source using the same animation importers as Cook.
pub fn read_flipbook(
    source: &DirAssetSource,
    path: &AssetSourcePath,
    importer: &str,
    id: AssetId,
) -> Result<SpriteAnimationSet, PreviewError> {
    if !matches!(
        importer,
        nara_asset::SPRITE_ANIMATION_IMPORTER | nara_asset::ASEPRITE_IMPORTER
    ) {
        return Err(PreviewError::MaterialSource {
            id,
            importer: nara_asset::SPRITE_ANIMATION_IMPORTER,
        });
    }
    let read_error = |source| PreviewError::ReadMaterial {
        path: path.to_string(),
        source,
    };
    let bytes = read_bytes(
        source,
        path,
        MAX_SPRITE_ANIMATION_SOURCE_BYTES as u64,
        read_error,
    )?;
    if importer == nara_asset::ASEPRITE_IMPORTER {
        return nara_cook::import_2d::preview_animation(path.as_str(), &bytes)
            .map_err(|error| read_error(io::Error::other(error)));
    }
    SpriteAnimationSet::from_ron_bytes(&bytes).map_err(|error| read_error(io::Error::other(error)))
}

fn read_image_record(
    source: &DirAssetSource,
    record: &AssetRecord,
) -> Result<ImageAsset, PreviewError> {
    match classify_preview_image(record.path().as_str()) {
        Some(PreviewImageKind::Raster) => read_raster(source, record),
        Some(PreviewImageKind::Ktx2) => read_ktx2(source, record),
        None => Err(PreviewError::UnsupportedImage(record.path().to_string())),
    }
}

pub(super) fn decode_primary_image_bytes(
    path: &str,
    bytes: &[u8],
    meta: &AssetMeta,
) -> Result<ImageAsset, PreviewError> {
    match classify_preview_image(path) {
        Some(PreviewImageKind::Raster) => decode_image_source(bytes, meta).map_err(|source| {
            PreviewError::DecodeImage(Box::new(ViewportImageDecodeError {
                path: path.to_owned(),
                source,
            }))
        }),
        Some(PreviewImageKind::Ktx2) => ktx2::decode_ktx2(bytes, Some(meta)).map_err(|source| {
            PreviewError::DecodeKtx2(Box::new(ViewportKtx2DecodeError {
                path: path.to_owned(),
                source,
            }))
        }),
        None => Err(PreviewError::UnsupportedImage(path.to_owned())),
    }
}

fn read_raster(source: &DirAssetSource, record: &AssetRecord) -> Result<ImageAsset, PreviewError> {
    let path = record.path();
    let bytes = read_bytes(source, path, MAX_PNG_BYTES as u64, |source| {
        PreviewError::ReadImage {
            path: path.to_string(),
            source,
        }
    })?;
    let decoded = match record.meta() {
        Some(meta) => decode_image_source(&bytes, meta),
        None => ImageAsset::from_encoded(&bytes, ImageColorSpace::Srgb).map_err(Into::into),
    };
    decoded.map_err(|source| {
        PreviewError::DecodeImage(Box::new(ViewportImageDecodeError {
            path: path.to_string(),
            source,
        }))
    })
}

fn read_ktx2(source: &DirAssetSource, record: &AssetRecord) -> Result<ImageAsset, PreviewError> {
    let path = record.path();
    let bytes = read_bytes(source, path, ktx2::MAX_KTX2_BYTES as u64, |source| {
        PreviewError::ReadImage {
            path: path.to_string(),
            source,
        }
    })?;
    ktx2::decode_ktx2(&bytes, record.meta()).map_err(|source| {
        PreviewError::DecodeKtx2(Box::new(ViewportKtx2DecodeError {
            path: path.to_string(),
            source,
        }))
    })
}

fn read_text(
    source: &DirAssetSource,
    path: &AssetSourcePath,
    limit: u64,
) -> Result<String, PreviewError> {
    let read_error = |source| PreviewError::ReadMaterial {
        path: path.to_string(),
        source,
    };
    let bytes = read_bytes(source, path, limit, read_error)?;
    String::from_utf8(bytes).map_err(|error| read_error(io::Error::other(error)))
}

pub(super) fn read_bytes(
    source: &DirAssetSource,
    path: &AssetSourcePath,
    limit: u64,
    read_error: impl FnOnce(io::Error) -> PreviewError,
) -> Result<Vec<u8>, PreviewError> {
    let mut bytes = Vec::new();
    VfsPath::new(path.as_str())
        .and_then(|path| source.open(&path))
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(read_error)?;
    if bytes.len() as u64 > limit {
        return Err(PreviewError::SourceTooLarge {
            path: path.to_string(),
            limit,
        });
    }
    Ok(bytes)
}

/// Import once per preview update so all views of a source observe the same edit.
#[derive(Default)]
struct ProductCache(HashMap<AssetId, Result<nara_cook::import_2d::SourceProducts, String>>);

impl ProductCache {
    fn get(
        &mut self,
        project: &nara_asset::source::ProjectAssetSource<'_>,
        database: &ProjectAssetDatabase,
        scope: &AssetPathScope,
        id: AssetId,
    ) -> anyhow::Result<&nara_asset::ImportedBundle> {
        self.0
            .entry(id)
            .or_insert_with(|| {
                source_products(
                    project,
                    database,
                    scope,
                    id,
                    nara_cook::import_2d::PreviewSelection::Tilesets,
                )
                .map_err(|e| e.to_string())
            })
            .as_ref()
            .map(|products| &products.bundle)
            .map_err(|message| anyhow::anyhow!("{message}"))
    }
}

fn source_products(
    project: &nara_asset::source::ProjectAssetSource<'_>,
    database: &ProjectAssetDatabase,
    scope: &AssetPathScope,
    id: AssetId,
    selection: nara_cook::import_2d::PreviewSelection,
) -> anyhow::Result<nara_cook::import_2d::SourceProducts> {
    let meta = database
        .record_for_stable_id(id)
        .and_then(AssetRecord::meta)
        .ok_or_else(|| anyhow::anyhow!("missing source metadata for {id}"))?;
    let limit = if meta.importer() == nara_asset::ASEPRITE_IMPORTER {
        MAX_SPRITE_ANIMATION_SOURCE_BYTES
    } else {
        nara_cook::import_2d::MAX_SOURCE_BYTES
    };
    let bytes = nara_core::vfs::read_bounded(&mut project.open_verified_asset(id)?, limit)?;
    let target = nara_asset::cook::host_import_target();
    let ctx =
        nara_asset::ImportContext::new(meta, &target).with_project_source(project, scope.clone());
    Ok(nara_cook::import_2d::preview_products(
        &bytes, &ctx, selection,
    )?)
}

pub use nara_cook::import_2d::HAS_SOURCE_IMPORTERS;

/// Enumerate real products of an indexed source for the editor's product picker.
pub fn editor_products(
    project: &nara_editor_core::EditorProject,
    id: AssetId,
) -> anyhow::Result<nara_cook::import_2d::SourceProducts> {
    let directory = DirAssetSource::new(project.directory())?;
    let database = project.asset_database();
    let scope = AssetPathScope::under(AssetSourcePath::new(
        project.manifest().paths.assets.as_str(),
    )?);
    source_products(
        &nara_asset::source::ProjectAssetSource::new(&directory, database),
        database,
        &scope,
        id,
        nara_cook::import_2d::PreviewSelection::All,
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::{
        AssetScanMode,
        image::{ImageExtent, ImageFormat},
    };
    use nara_scene::authoring::{SceneDocument, SceneEntity, SpriteSource};
    use std::fs;

    // 2x2 solid red-crimson (240, 20, 40) baseline JPEG (quality 95).
    const TEST_JPEG_2X2: &[u8] = &[
        0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00, 0x02, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x02, 0x01, 0x01, 0x01, 0x02, 0x02, 0x02, 0x02, 0x02, 0x04, 0x03, 0x02, 0x02, 0x02,
        0x02, 0x05, 0x04, 0x04, 0x03, 0x04, 0x06, 0x05, 0x06, 0x06, 0x06, 0x05, 0x06, 0x06, 0x06,
        0x07, 0x09, 0x08, 0x06, 0x07, 0x09, 0x07, 0x06, 0x06, 0x08, 0x0b, 0x08, 0x09, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x06, 0x08, 0x0b, 0x0c, 0x0b, 0x0a, 0x0c, 0x09, 0x0a, 0x0a, 0x0a, 0xff,
        0xdb, 0x00, 0x43, 0x01, 0x02, 0x02, 0x02, 0x02, 0x02, 0x02, 0x05, 0x03, 0x03, 0x05, 0x0a,
        0x07, 0x06, 0x07, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a,
        0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0x0a, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00, 0x02,
        0x00, 0x02, 0x03, 0x01, 0x22, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01, 0xff, 0xc4, 0x00,
        0x1f, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b,
        0xff, 0xc4, 0x00, 0xb5, 0x10, 0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03, 0x05, 0x05,
        0x04, 0x04, 0x00, 0x00, 0x01, 0x7d, 0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21,
        0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08,
        0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a,
        0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37,
        0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56,
        0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75,
        0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93,
        0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9,
        0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6,
        0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
        0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7,
        0xf8, 0xf9, 0xfa, 0xff, 0xc4, 0x00, 0x1f, 0x01, 0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01,
        0x01, 0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05,
        0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0xff, 0xc4, 0x00, 0xb5, 0x11, 0x00, 0x02, 0x01, 0x02,
        0x04, 0x04, 0x03, 0x04, 0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77, 0x00, 0x01, 0x02,
        0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22,
        0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15,
        0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
        0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47,
        0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66,
        0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84,
        0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a,
        0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7,
        0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4,
        0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea,
        0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa, 0xff, 0xda, 0x00, 0x0c, 0x03, 0x01,
        0x00, 0x02, 0x11, 0x03, 0x11, 0x00, 0x3f, 0x00, 0xf9, 0x7e, 0x8a, 0x28, 0xaf, 0xc4, 0xcf,
        0xf6, 0xc0, 0xff, 0xd9,
    ];

    // 2x2 solid RGBA (12, 180, 99, 200) lossless VP8L WebP.
    const TEST_WEBP_2X2: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x1e, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50, 0x38,
        0x4c, 0x11, 0x00, 0x00, 0x00, 0x2f, 0x01, 0x40, 0x00, 0x10, 0x07, 0x50, 0xda, 0x32, 0x74,
        0xac, 0xc8, 0x81, 0x88, 0xe8, 0x7f, 0x00, 0x00,
    ];

    #[test]
    fn supports_and_decodes_jpeg_and_webp_thumbnails_and_preview_assets() {
        for supported in [
            "sprite.png",
            "sprite.PNG",
            "photo.jpg",
            "photo.JPG",
            "photo.jpeg",
            "photo.JPEG",
            "ui.webp",
            "ui.WEBP",
            "packed.ktx2",
        ] {
            assert!(
                supports_image(supported),
                "expected support for {supported}"
            );
        }
        for unsupported in ["sky.hdr", "sky.exr", "art.psd", "legacy.bmp"] {
            assert!(
                !supports_image(unsupported),
                "expected rejection for {unsupported}"
            );
            let err = decode_thumbnail_image(unsupported, TEST_JPEG_2X2).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        }

        // Real JPEG thumbnail decode.
        for name in ["photo.jpg", "photo.JPEG"] {
            let decoded = decode_thumbnail_image(name, TEST_JPEG_2X2).unwrap();
            assert_eq!(decoded.extent(), ImageExtent::new(2, 2));
            assert_eq!(decoded.format(), ImageFormat::Rgba8);
            assert_eq!(decoded.color_space(), ImageColorSpace::Srgb);
            let px = &decoded.pixels()[..4];
            assert!(px[0] > 210 && px[1] < 50 && px[2] < 70 && px[3] == 255);
        }

        // Real lossless WebP thumbnail decode.
        let decoded_webp = decode_thumbnail_image("sprite.webp", TEST_WEBP_2X2).unwrap();
        assert_eq!(decoded_webp.extent(), ImageExtent::new(2, 2));
        assert_eq!(decoded_webp.format(), ImageFormat::Rgba8);
        assert_eq!(decoded_webp.color_space(), ImageColorSpace::Srgb);
        assert_eq!(decoded_webp.pixels(), [12, 180, 99, 200].repeat(4));

        // Animated WebP guard remains enforced by ImageAsset::from_encoded.
        let vp8l_chunk = &TEST_WEBP_2X2[12..];
        let mut anmf_payload = Vec::with_capacity(16 + vp8l_chunk.len());
        anmf_payload.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0, 0, 100, 0, 0, 0]);
        anmf_payload.extend_from_slice(vp8l_chunk);
        let mut anim_body = Vec::new();
        anim_body.extend_from_slice(b"WEBP");
        anim_body.extend_from_slice(b"VP8X");
        anim_body.extend_from_slice(&10u32.to_le_bytes());
        anim_body.extend_from_slice(&[0x12, 0, 0, 0, 1, 0, 0, 1, 0, 0]);
        anim_body.extend_from_slice(b"ANIM");
        anim_body.extend_from_slice(&6u32.to_le_bytes());
        anim_body.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        anim_body.extend_from_slice(b"ANMF");
        anim_body.extend_from_slice(&(anmf_payload.len() as u32).to_le_bytes());
        anim_body.extend_from_slice(&anmf_payload);
        if !anmf_payload.len().is_multiple_of(2) {
            anim_body.push(0);
        }
        let mut anim_webp = Vec::with_capacity(8 + anim_body.len());
        anim_webp.extend_from_slice(b"RIFF");
        anim_webp.extend_from_slice(&(anim_body.len() as u32).to_le_bytes());
        anim_webp.extend_from_slice(&anim_body);
        assert!(decode_thumbnail_image("anim.webp", &anim_webp).is_err());

        // Viewport PreviewAssets::load decodes JPEG and WebP sprite assets from disk.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let jpg_id: AssetId = "0193a100-9999-7000-8000-000000000001".parse().unwrap();
        let webp_id: AssetId = "0193a100-9999-7000-8000-000000000002".parse().unwrap();
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("assets/photo.jpg"), TEST_JPEG_2X2).unwrap();
        fs::write(
            root.join("assets/photo.jpg.meta"),
            format!(r#"AssetMeta(id:"{jpg_id}",importer:"nara.image",settings:())"#),
        )
        .unwrap();
        fs::write(root.join("assets/icon.webp"), TEST_WEBP_2X2).unwrap();
        fs::write(
            root.join("assets/icon.webp.meta"),
            format!(r#"AssetMeta(id:"{webp_id}",importer:"nara.image",settings:(srgb:false))"#),
        )
        .unwrap();

        let mut doc = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7838373".parse().unwrap());
        for (idx, image_id) in [(1u16, jpg_id), (2u16, webp_id)] {
            let mut entity = SceneEntity::new(
                format!("80b87da8-b82a-4a5f-90d0-ab6ea377{idx:04x}")
                    .parse()
                    .unwrap(),
                format!("Sprite{idx}"),
            );
            entity
                .set(&SpriteSource {
                    image: Some(AssetProductRef::primary(image_id)),
                    ..SpriteSource::default()
                })
                .unwrap();
            doc.entities.push(entity);
        }

        let source = DirAssetSource::new(root).unwrap();
        let database = ProjectAssetDatabase::scan(
            root,
            &[AssetSourcePath::new("assets").unwrap()],
            AssetScanMode::ReadOnly,
        )
        .unwrap();
        let preview =
            PreviewAssets::load(&doc, &source, &database, &PreviewAssets::default()).unwrap();
        assert_eq!(preview.diagnostics().count(), 0);
        let jpg_img = preview.images.get(&jpg_id).expect("loaded JPEG preview");
        assert_eq!(jpg_img.extent(), ImageExtent::new(2, 2));
        assert_eq!(jpg_img.color_space(), ImageColorSpace::Srgb);
        let webp_img = preview.images.get(&webp_id).expect("loaded WebP preview");
        assert_eq!(webp_img.extent(), ImageExtent::new(2, 2));
        assert_eq!(webp_img.color_space(), ImageColorSpace::Linear);
        assert_eq!(webp_img.pixels(), [12, 180, 99, 200].repeat(4));
    }
}
