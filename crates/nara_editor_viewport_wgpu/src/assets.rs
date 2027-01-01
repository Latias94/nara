use std::{
    collections::{HashMap, hash_map::Entry},
    io::{Error as IoError, ErrorKind},
    path::PathBuf,
    sync::Arc,
};

use nara_asset::tilemap::TileSetAsset;
use nara_asset::{
    AssetMeta, AssetPathScope, AssetProductRef, AssetRecord, AssetSourceKind, AssetSourcePath,
    NpakEntryKind, ProjectAssetDatabase, SuffixClassification, classify_authoring_filename,
    image::{ImageAsset, ImageContentHash},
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

use super::{PreviewError, ViewportMaterialError, scene::typed};

mod io;
mod ktx2;
mod model;
mod tilemap_products;
pub(crate) use io::{decode_primary_image_bytes, read_bytes};
pub use io::{decode_thumbnail_image, read_flipbook, supports_image};
use io::{
    image_byte_limit, load_image_diagnostic_fallback, load_sprite_image, material_path, read_text,
};
pub use ktx2::Ktx2DecodeError;
#[cfg(test)]
pub(crate) use ktx2::encode_test_ktx2;
pub use model::{CollisionModels, model_thumbnail};
pub(super) use model::{PreparedModel, Surfaces};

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
        let import_error = |error| read_error(IoError::other(error));
        let mut registry = nara_asset::ImporterRegistry::new();
        nara_render_2d::material::register_wesl_importers(&mut registry).map_err(import_error)?;
        let (bundle, dependencies) = registry
            .import_with_dependencies(&bytes, &context)
            .map_err(import_error)?;
        let shader = std::str::from_utf8(&bundle.primary().bytes)
            .map_err(|error| read_error(IoError::other(error)))?;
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
                            source: IoError::other(error),
                        });
                    }
                    read_flipbook(source, path, importer, id)
                });
            let set = match result {
                Ok(set) => Some(set),
                Err(error) => {
                    let transient = matches!(&error, PreviewError::ReadMaterial { source, .. } if source.kind() != ErrorKind::NotFound);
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
                .filter_map(|cause| cause.downcast_ref::<IoError>())
                .any(|error| {
                    matches!(
                        error.kind(),
                        ErrorKind::WouldBlock
                            | ErrorKind::Interrupted
                            | ErrorKind::NotFound
                            | ErrorKind::UnexpectedEof
                            | ErrorKind::TimedOut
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
mod tests;
