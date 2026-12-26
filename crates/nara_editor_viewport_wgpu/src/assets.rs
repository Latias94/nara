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
    image::{ImageAsset, ImageColorSpace, ImageContentHash, MAX_PNG_BYTES, decode_png_source},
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
    Png,
    Ktx2,
}

fn classify_preview_image(path: &str) -> Option<PreviewImageKind> {
    match classify_authoring_filename(path) {
        Some(SuffixClassification::Importer {
            importer: IMAGE_IMPORTER,
            primary_kind: Some(NpakEntryKind::Image),
            suffix,
            ..
        }) => match suffix {
            "png" => Some(PreviewImageKind::Png),
            "ktx2" => Some(PreviewImageKind::Ktx2),
            _ => None,
        },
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

/// Decodes raw preview image bytes (PNG or KTX2) for thumbnail generation.
pub fn decode_thumbnail_image(path: &str, bytes: &[u8]) -> Result<ImageAsset, io::Error> {
    let image = match classify_preview_image(path) {
        Some(PreviewImageKind::Png) => {
            ImageAsset::from_png(bytes, ImageColorSpace::Srgb).map_err(io::Error::other)?
        }
        Some(PreviewImageKind::Ktx2) => ktx2::decode_ktx2(bytes, None).map_err(io::Error::other)?,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported image preview format: {path}"),
            ));
        }
    };
    image.decode_base_rgba8().map_err(io::Error::other)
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
    pub(crate) tilesets: HashMap<AssetId, TileSetAsset>,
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
                strict.extend(sprite.image);
                if let Some(key) = sprite.normal_map {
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
        for id in flipbooks {
            let record = database.record_for_stable_id(id);
            let result = record
                .and_then(|row| Some((row.path(), row.meta()?.importer())))
                .ok_or(PreviewError::MaterialSource {
                    id,
                    importer: nara_asset::SPRITE_ANIMATION_IMPORTER,
                })
                .and_then(|(path, importer)| read_flipbook(source, path, importer, id));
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
            let tileset_key = AssetProductRef::primary(map.tileset);
            if !assets.tilesets.contains_key(&map.tileset)
                && !assets.errors.contains_key(&tileset_key)
            {
                match tilemap_products::load_tileset_product(source, database, &scope, map.tileset)
                {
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
            image_products,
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

    pub fn tileset(&self, id: AssetId) -> Option<&TileSetAsset> {
        self.tilesets.get(&id)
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
    tilesets: &mut HashMap<AssetId, TileSetAsset>,
    images: &mut HashMap<AssetId, ImageAsset>,
    previous: &PreviewAssets,
    same_root: bool,
    id: AssetId,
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
        Some(PreviewImageKind::Png) => {
            let image = read_png(source, record)?;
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

/// Loads a tileset backing image (PNG or KTX2), keeping the last valid image and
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
        return nara_cook::import_2d::import_aseprite_json(&bytes)
            .map(|sheet| sheet.animation)
            .map_err(|error| read_error(io::Error::other(error)));
    }
    SpriteAnimationSet::from_ron_bytes(&bytes).map_err(|error| read_error(io::Error::other(error)))
}

fn read_image_record(
    source: &DirAssetSource,
    record: &AssetRecord,
) -> Result<ImageAsset, PreviewError> {
    match classify_preview_image(record.path().as_str()) {
        Some(PreviewImageKind::Png) => read_png(source, record),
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
        Some(PreviewImageKind::Png) => decode_png_source(bytes, meta).map_err(|source| {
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

fn read_png(source: &DirAssetSource, record: &AssetRecord) -> Result<ImageAsset, PreviewError> {
    let path = record.path();
    let bytes = read_bytes(source, path, MAX_PNG_BYTES as u64, |source| {
        PreviewError::ReadImage {
            path: path.to_string(),
            source,
        }
    })?;
    let decoded = match record.meta() {
        Some(meta) => decode_png_source(&bytes, meta),
        None => ImageAsset::from_png(&bytes, ImageColorSpace::Srgb).map_err(Into::into),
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
