use std::{
    collections::{HashMap, hash_map::Entry},
    io::{self, Read as _},
    path::PathBuf,
    sync::Arc,
};

use nara_asset::tilemap::{MAX_TILESET_SOURCE_BYTES, TileSetAsset};
use nara_asset::{
    AssetPathScope, AssetProductRef, AssetRecord, AssetSourceKind, AssetSourcePath,
    ProjectAssetDatabase,
    image::{ImageAsset, ImageColorSpace, ImageContentHash, MAX_PNG_BYTES, decode_png_source},
};
use nara_core::{
    AssetId,
    vfs::{DirAssetSource, VfsPath},
};
use nara_render_2d::material::{Material2dBinding, SpriteMaterialAsset};
use nara_scene::authoring::{SceneDocument, SpriteSource};
use nara_scene::components::TilemapSource;
use nara_scene::components::{ModelScene3dSource, SkyboxSource};

use super::{ViewportError, ViewportImageDecodeError, ViewportMaterialError, scene::typed};

mod model;
pub(crate) use model::{CollisionModels, model_thumbnail};
pub(super) use model::{PreparedModel, Surfaces};

pub(crate) fn supports_image(path: &str) -> bool {
    use nara_asset::{IMAGE_IMPORTER, SuffixClassification, classify_authoring_filename};
    matches!(
        classify_authoring_filename(path),
        Some(SuffixClassification::Importer {
            importer: IMAGE_IMPORTER,
            suffix: "png",
            ..
        })
    )
}
const MAX_MATERIAL_BYTES: u64 = 64 * 1024;
const MAX_SHADER_BYTES: u64 = 1024 * 1024;

/// Immutable preview inputs resolved against one project index and prepared without a GPU.
#[derive(Clone, Default)]
pub struct PreviewAssets {
    pub(super) surfaces: Surfaces,
    pub(super) models: HashMap<AssetProductRef, Arc<PreparedModel>>,
    pub(super) errors: std::collections::BTreeMap<AssetProductRef, Arc<ViewportError>>,
    pub(crate) root: Option<PathBuf>,
    pub(crate) tilesets: HashMap<AssetId, TileSetAsset>,
    pub(crate) images: HashMap<AssetId, ImageAsset>,
    pub(crate) materials: HashMap<AssetId, PreparedMaterial>,
}

#[derive(Clone)]
pub(crate) struct PreparedMaterial {
    source: SpriteMaterialAsset,
    pub(crate) binding: Material2dBinding,
}

impl PreviewAssets {
    /// Reads only the sources referenced by the expanded preview. Compatible unchanged material
    /// inputs reuse their validated generation across reloads.
    pub fn load(
        document: &SceneDocument,
        source: &DirAssetSource,
        database: &ProjectAssetDatabase,
        previous: &Self,
    ) -> Result<Self, ViewportError> {
        let paths = if source.root().join("nara.toml").is_file() {
            nara_project::workflow::read_project_paths(source.root())
                .map_err(|error| ViewportError::AssetRoot(error.to_string()))?
        } else {
            nara_project::ProjectPaths::default()
        };
        let root = AssetSourcePath::new(paths.assets)
            .map_err(|error| ViewportError::AssetRoot(error.to_string()))?;
        Self::load_scoped(
            document,
            source,
            database,
            AssetPathScope::under(root),
            previous,
        )
    }

    pub(crate) fn load_scoped(
        document: &SceneDocument,
        source: &DirAssetSource,
        database: &ProjectAssetDatabase,
        scope: AssetPathScope,
        previous: &Self,
    ) -> Result<Self, ViewportError> {
        let mut assets = Self {
            root: Some(source.root().to_path_buf()),
            ..Self::default()
        };
        let same_root = previous.root == assets.root;
        let mut overrides = Vec::new();
        let mut sky_products = Vec::new();
        for row in &document.entities {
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
                                .insert(key, Arc::new(ViewportError::Model { model: key, source }));
                            if let Some(previous) = cached {
                                assets.models.insert(key, previous.clone());
                            }
                        }
                    }
                }
            }
            let sky_image = typed::<SkyboxSource>(row)?.and_then(|sky| sky.image);
            sky_products.extend(sky_image.filter(|key| !key.is_primary()));
            if let Some(key) = sky_image.filter(|key| key.is_primary())
                && let Entry::Vacant(entry) = assets.images.entry(key.source_id())
            {
                match image_record(database, key.source_id())
                    .and_then(|record| read_png(source, record))
                {
                    Ok(image) => {
                        entry.insert(image);
                    }
                    Err(error) => {
                        assets.errors.insert(key, Arc::new(error));
                    }
                }
            }
            if let Some(map) = typed::<TilemapSource>(row)? {
                let set = match assets.tilesets.entry(map.tileset) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let path =
                            material_path(database, map.tileset, nara_asset::TILESET_IMPORTER)?;
                        let text = read_text(source, path, MAX_TILESET_SOURCE_BYTES as u64)?;
                        let set = TileSetAsset::from_ron(&text)
                            .map_err(|error| ViewportError::Tilemap(format!("{path}: {error}")))?;
                        if let Entry::Vacant(image) = assets.images.entry(set.image) {
                            image.insert(read_png(source, image_record(database, set.image)?)?);
                        }
                        entry.insert(set)
                    }
                };
                map.validate()
                    .and_then(|()| map.validate_tile_indices(set.tiles.len()))
                    .map_err(|error| ViewportError::Tilemap(error.to_string()))?;
            }
            let Some(sprite) = typed::<SpriteSource>(row)? else {
                continue;
            };
            if let Some(id) = sprite.image
                && let Entry::Vacant(entry) = assets.images.entry(id)
            {
                let record = image_record(database, id)?;
                let image = read_png(source, record)?;
                let image = previous
                    .images
                    .get(&id)
                    .filter(|cached| same_root && cached.content_hash() == image.content_hash())
                    .cloned()
                    .unwrap_or(image);
                entry.insert(image);
            }
            if let Some(id) = sprite.material
                && let Entry::Vacant(entry) = assets.materials.entry(id)
            {
                let path = material_path(database, id, "nara.material")?;
                let text = read_text(source, path, MAX_MATERIAL_BYTES)?;
                let material = SpriteMaterialAsset::from_ron(&text).map_err(|source| {
                    ViewportError::Material(Box::new(ViewportMaterialError {
                        path: path.to_string(),
                        source,
                    }))
                })?;
                let shader_path = material_path(database, material.shader(), "nara.shader")?;
                let shader = read_text(source, shader_path, MAX_SHADER_BYTES)?;
                let binding = if let Some(cached) = previous.materials.get(&id).filter(|cached| {
                    same_root
                        && cached.source == material
                        && cached.binding.generation().shader().user_source() == shader
                }) {
                    cached.binding.clone()
                } else {
                    material.bind(&shader).map_err(|source| {
                        ViewportError::Material(Box::new(ViewportMaterialError {
                            path: shader_path.to_string(),
                            source,
                        }))
                    })?
                };
                entry.insert(PreparedMaterial {
                    source: material,
                    binding,
                });
            }
        }
        assets.resolve_surfaces(
            source,
            database,
            &scope,
            same_root.then_some(previous),
            overrides,
            sky_products,
        );
        Ok(assets)
    }

    pub fn diagnostics(&self) -> impl Iterator<Item = &ViewportError> {
        self.errors.values().map(Arc::as_ref)
    }

    pub(crate) fn needs_retry(&self) -> bool {
        self.diagnostics().any(|error| {
            if nara_asset::watch::is_transient_reload_error(error) {
                return true;
            }
            let ViewportError::Model { source, .. } = error else {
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

    pub fn image_hash(&self, id: AssetId) -> Option<ImageContentHash> {
        Some(self.images.get(&id)?.content_hash())
    }

    pub fn material(&self, id: AssetId) -> Option<&Material2dBinding> {
        Some(&self.materials.get(&id)?.binding)
    }

    /// Compares rendered inputs. A source move with identical content does not require a draw.
    pub fn same_content(&self, other: &Self) -> bool {
        self.root == other.root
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

fn image_record(
    database: &ProjectAssetDatabase,
    id: AssetId,
) -> Result<&AssetRecord, ViewportError> {
    let record = database
        .record_for_stable_id(id)
        .ok_or(ViewportError::MissingImageAsset { id })?;
    if record.source_kind() != &AssetSourceKind::Image {
        return Err(ViewportError::InvalidImageAssetKind {
            id,
            path: record.path().to_string(),
            kind: record.source_kind().clone(),
        });
    }
    if !supports_image(record.path().as_str()) {
        return Err(ViewportError::UnsupportedImage(record.path().to_string()));
    }
    Ok(record)
}

fn material_path<'a>(
    database: &'a ProjectAssetDatabase,
    id: AssetId,
    importer: &'static str,
) -> Result<&'a AssetSourcePath, ViewportError> {
    database
        .record_for_stable_id(id)
        .filter(|record| matches!(record.source_kind(), AssetSourceKind::Other(kind) if kind == importer))
        .map(AssetRecord::path)
        .ok_or(ViewportError::MaterialSource { id, importer })
}

fn read_png(source: &DirAssetSource, record: &AssetRecord) -> Result<ImageAsset, ViewportError> {
    let path = record.path();
    let bytes = read_bytes(source, path, MAX_PNG_BYTES as u64, |source| {
        ViewportError::ReadImage {
            path: path.to_string(),
            source,
        }
    })?;
    let decoded = match record.meta() {
        Some(meta) => decode_png_source(&bytes, meta),
        None => ImageAsset::from_png(&bytes, ImageColorSpace::Srgb).map_err(Into::into),
    };
    decoded.map_err(|source| {
        ViewportError::DecodeImage(Box::new(ViewportImageDecodeError {
            path: path.to_string(),
            source,
        }))
    })
}

fn read_text(
    source: &DirAssetSource,
    path: &AssetSourcePath,
    limit: u64,
) -> Result<String, ViewportError> {
    let read_error = |source| ViewportError::ReadMaterial {
        path: path.to_string(),
        source,
    };
    let bytes = read_bytes(source, path, limit, read_error)?;
    String::from_utf8(bytes).map_err(|error| read_error(io::Error::other(error)))
}

fn read_bytes(
    source: &DirAssetSource,
    path: &AssetSourcePath,
    limit: u64,
    read_error: impl FnOnce(io::Error) -> ViewportError,
) -> Result<Vec<u8>, ViewportError> {
    let mut bytes = Vec::new();
    VfsPath::new(path.as_str())
        .and_then(|path| source.open(&path))
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(read_error)?;
    if bytes.len() as u64 > limit {
        return Err(ViewportError::SourceTooLarge {
            path: path.to_string(),
            limit,
        });
    }
    Ok(bytes)
}
