use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read as _, Seek, Write},
    path::{Path, PathBuf},
};

use nara_asset::{
    AssetMeta, AssetProductRef, AssetRecord, AssetScanMode, AssetSourcePath, ImportContext,
    ImportedBundle, ImportedProduct, ImporterRegistry, ProjectAssetDatabase,
    cook::{ImportCache, ImportCacheError, ImportCacheKey},
    cooked::{
        MAX_NPAK_LZ4_BYTES, NpakCompression, NpakEntryKind, NpakError, NpakInput, write_npak,
    },
    model::{Material3dAsset, MeshAsset, ModelAsset, SkeletonAsset},
    source::ProjectAssetSource,
    tilemap::TileSetAsset,
};
use nara_audio::{AudioClipSource, AudioCodec, cooked_audio_codec};
use nara_core::{AssetId, EntityUuid, vfs::DirAssetSource};
use nara_reflect::ComponentSchemaCatalog;
use nara_render::{
    animation::{SpriteAnimationSet, validate_sprite_animation_clip},
    material::SpriteMaterialAsset,
};
use nara_scene::{
    authoring::{
        SceneDocument, SpriteSource, TilemapSource, builtin_component_schemas,
        prefab::expand_prefabs,
    },
    components::{AnimationSource, SpriteAnimatorSource},
    cook::{CookSceneError, cook_flattened_scene},
    cooked::CookedScene,
};

use super::{DeliveryError, DeliveryReport, check_stop};

pub(super) mod importers;

const SCENE: &str = "nara.scene";
const PREFAB: &str = "nara.prefab";
const IMAGE: &str = "nara.image";
const MATERIAL: &str = "nara.material";
const SHADER: &str = "nara.shader";
const AUDIO: &str = "nara.audio";
const FONT: &str = "nara.font";
const TILESET: &str = "nara.tileset";
const SPRITE_ANIMATION: &str = "nara.sprite-animation";
const PROPERTY_ANIMATION: &str = "nara.property-animation";
const RAW: &str = "nara.raw";

const DOCUMENT_LIMIT: usize = 64 * 1024 * 1024;

pub(super) struct Cooker {
    source: DirAssetSource,
    database: ProjectAssetDatabase,
    project_schemas: ComponentSchemaCatalog,
    catalog: ComponentSchemaCatalog,
    cache: ImportCache,
    importers: ImporterRegistry,
    platform: String,
    cache_hits: usize,
    cache_misses: usize,
}

struct TilemapReference {
    scene: AssetId,
    entity: EntityUuid,
    tileset: AssetId,
    largest_cell: u16,
}

struct SpriteAnimationReference {
    scene: AssetId,
    entity: EntityUuid,
    clip: String,
}

#[derive(Default)]
struct SceneAssetLinks {
    tilemaps: Vec<TilemapReference>,
    tile_counts: BTreeMap<AssetId, usize>,
    sprite_animations: BTreeMap<AssetId, Vec<SpriteAnimationReference>>,
    product_kinds: Vec<(AssetProductRef, AssetProductRef, NpakEntryKind)>,
}

impl Cooker {
    pub(super) fn open(
        project: &Path,
        asset_root: &str,
        scan_mode: AssetScanMode,
        project_schemas: ComponentSchemaCatalog,
        importers: ImporterRegistry,
    ) -> Result<Self, DeliveryError> {
        let root = AssetSourcePath::new(asset_root)
            .map_err(|_| super::ProjectCheckError::AssetDirectory(asset_root.to_owned()))?;
        let source = DirAssetSource::new(project)?;
        let database = ProjectAssetDatabase::scan(source.root(), &[root], scan_mode)?;
        let builtin = builtin_component_schemas()?;
        let custom = project_schemas
            .components()
            .iter()
            .filter(|schema| builtin.iter().all(|internal| internal.id() != schema.id()));
        let catalog =
            ComponentSchemaCatalog::from_components(builtin.iter().chain(custom).cloned())?;
        let cache = ImportCache::new(source.root())?;
        Ok(Self {
            source,
            database,
            project_schemas,
            catalog,
            cache,
            importers,
            platform: host_platform(),
            cache_hits: 0,
            cache_misses: 0,
        })
    }

    pub(super) fn cook(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        stop: &mut impl FnMut() -> bool,
    ) -> Result<Pack, DeliveryError> {
        for id in scenes {
            self.require_importer(*id, SCENE)?;
        }
        let mut pending: BTreeSet<_> = scenes
            .iter()
            .chain(assets)
            .copied()
            .map(AssetProductRef::primary)
            .collect();
        let mut imported = BTreeSet::new();
        let mut pack = BTreeMap::new();
        let mut links = SceneAssetLinks::default();
        while let Some(reference) = pending.pop_first() {
            check_stop(stop)?;
            let id = reference.source_id();
            if imported.insert(id) {
                let source = self.asset(id)?;
                let (bundle, hit) = self.cook_asset(source, &mut links)?;
                for product in bundle.into_products() {
                    let product_ref = product.reference;
                    let (payload, dependencies) = self.pack_product(source, product, &mut links)?;
                    pack.insert(product_ref, payload);
                    pending.extend(
                        dependencies
                            .into_iter()
                            .filter(|reference| !pack.contains_key(reference)),
                    );
                }
                self.cache_hits += usize::from(hit);
                self.cache_misses += usize::from(!hit);
            }
            if !pack.contains_key(&reference) {
                return Err(DeliveryError::MissingProduct(reference));
            }
        }
        for map in links.tilemaps {
            let tiles = *links
                .tile_counts
                .get(&map.tileset)
                .ok_or(DeliveryError::MissingAsset(map.tileset))?;
            if usize::from(map.largest_cell) > tiles {
                return Err(self.asset(map.scene)?.error(format!(
                    "tilemap on {} selects tile {} from tileset '{}' with {tiles} tiles",
                    map.entity, map.largest_cell, map.tileset
                )));
            }
        }
        for (id, references) in links.sprite_animations {
            check_stop(stop)?;
            let asset = self.asset(id)?;
            let set = pack
                .get(&AssetProductRef::primary(id))
                .map(|payload| SpriteAnimationSet::from_cooked(&payload.bytes))
                .transpose()
                .map_err(|error| asset.error(error))?;
            for reference in references {
                if let Err(error) = validate_sprite_animation_clip(
                    reference.entity,
                    id,
                    &reference.clip,
                    set.as_ref(),
                ) {
                    return Err(self.asset(reference.scene)?.error(error));
                }
            }
        }
        for (owner, product, expected) in links.product_kinds {
            let actual = pack
                .get(&product)
                .ok_or(DeliveryError::MissingProduct(product))?
                .kind;
            if actual != expected {
                return Err(self.asset(owner.source_id())?.error(format!(
                    "product {owner} expects {product} to have kind {expected:?}, found {actual:?}"
                )));
            }
        }
        Ok(Pack(pack))
    }

    pub(super) fn report(
        &self,
        archive: PathBuf,
        executable: Option<PathBuf>,
        bytes: u64,
        assets: usize,
    ) -> DeliveryReport {
        DeliveryReport {
            archive,
            executable,
            assets,
            bytes,
            cache_hits: self.cache_hits,
            cache_misses: self.cache_misses,
        }
    }

    fn cook_asset(
        &self,
        asset: Source<'_>,
        links: &mut SceneAssetLinks,
    ) -> Result<(ImportedBundle, bool), DeliveryError> {
        let importer = asset.meta.importer();
        // Scene documents need the project Schema catalog and prefab graph before wire encoding.
        if importer == SCENE {
            let (bytes, dependencies, hit) = self.cook_scene(asset, links)?;
            return Ok((
                ImportedBundle::primary_only(asset.id, NpakEntryKind::Scene, bytes, dependencies),
                hit,
            ));
        }
        if importer == PREFAB {
            return Err(asset.error("prefabs are expanded into scenes during Cook"));
        }
        if importer == RAW {
            let path = asset.record.path().as_str().to_ascii_lowercase();
            if [".ron", ".meta", ".png"]
                .iter()
                .any(|suffix| path.ends_with(suffix))
            {
                return Err(asset.error("authoring files require a cooked importer"));
            }
        }
        let adapter = self
            .importers
            .resolve(asset.meta)
            .map_err(|error| asset.error(error))?;
        let bytes = self.read(asset, adapter.source_limit())?;
        let source = ProjectAssetSource::new(&self.source, &self.database);
        let context = ImportContext::new(asset.meta, &self.platform)
            .with_source(&source)
            .with_source_path(asset.record.path());
        if !adapter.caches_outputs() {
            let bundle = self
                .importers
                .import(&bytes, &context)
                .map_err(|error| asset.error(error))?;
            return Ok((bundle, false));
        }
        let key = ImportCacheKey::new(
            &bytes,
            asset.meta.as_ron().as_bytes(),
            adapter.version(),
            &self.platform,
        );
        let mut miss = false;
        let bundle = self
            .cache
            .get_or_insert_bundle_with(key, || {
                miss = true;
                self.importers.import(&bytes, &context)
            })
            .map_err(|error| asset.error(error))?;
        Ok((bundle, !miss))
    }

    fn pack_product(
        &self,
        asset: Source<'_>,
        product: ImportedProduct,
        links: &mut SceneAssetLinks,
    ) -> Result<(Payload, Vec<AssetProductRef>), DeliveryError> {
        let ImportedProduct {
            reference,
            kind,
            bytes,
            mut dependencies,
        } = product;
        if asset.meta.importer() == MATERIAL {
            let material =
                SpriteMaterialAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
            self.require_importer(material.shader(), SHADER)?;
        }
        if asset.meta.importer() == TILESET {
            let tileset = TileSetAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
            self.require_importer(tileset.image, IMAGE)?;
            links
                .tile_counts
                .insert(reference.source_id(), tileset.tiles.len());
        }
        let linked: Vec<_> = match kind {
            NpakEntryKind::Mesh => {
                MeshAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
                Vec::new()
            }
            NpakEntryKind::Skeleton => {
                SkeletonAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
                Vec::new()
            }
            NpakEntryKind::Model => ModelAsset::from_cooked(&bytes)
                .map_err(|error| asset.error(error))?
                .dependencies()
                .collect(),
            NpakEntryKind::Material3d => Material3dAsset::from_cooked(&bytes)
                .map_err(|error| asset.error(error))?
                .dependencies()
                .collect(),
            _ => Vec::new(),
        };
        for (target, expected) in linked {
            if target == reference {
                return Err(asset.error(format!("product {reference} links to itself")));
            }
            dependencies.push(target);
            links.product_kinds.push((reference, target, expected));
        }
        let compress = match kind {
            NpakEntryKind::Audio => matches!(
                cooked_audio_codec(&bytes).map_err(|error| asset.error(error))?,
                AudioCodec::PcmWav
            ),
            NpakEntryKind::Font => true,
            _ => bytes.len() >= 1_024,
        };
        let compression = if !compress {
            NpakCompression::None
        } else if bytes.len() <= MAX_NPAK_LZ4_BYTES {
            NpakCompression::Lz4
        } else {
            NpakCompression::Zstd
        };
        Ok((
            Payload {
                kind,
                bytes,
                compression,
            },
            dependencies,
        ))
    }

    fn cook_scene(
        &self,
        asset: Source<'_>,
        links: &mut SceneAssetLinks,
    ) -> Result<(Vec<u8>, Vec<AssetProductRef>, bool), DeliveryError> {
        let source = self.read(asset, DOCUMENT_LIMIT)?;
        let scene = self.parse_document(asset, &source)?;
        let mut prefab_inputs = BTreeMap::new();
        let expanded = expand_prefabs(&scene, &self.catalog, |id| {
            let prefab = self.require_importer(id, PREFAB)?;
            let source = self.read(prefab, DOCUMENT_LIMIT)?;
            let mut fingerprint = blake3::Hasher::new();
            fingerprint.update(blake3::hash(&source).as_bytes());
            fingerprint.update(blake3::hash(prefab.meta.as_ron().as_bytes()).as_bytes());
            prefab_inputs.insert(id, fingerprint.finalize());
            self.parse_document(prefab, &source)
        })?;
        let mut fingerprint = blake3::Hasher::new();
        fingerprint.update(self.catalog.fingerprint().as_bytes());
        for (id, hash) in prefab_inputs {
            fingerprint.update(id.as_uuid().as_bytes());
            fingerprint.update(hash.as_bytes());
        }
        let version = format!("nara.scene.nscn.v3.{}", fingerprint.finalize().to_hex());
        let (bytes, hit) = self.cached(asset, source, &version, |_| {
            cook_flattened_scene(&expanded.document, &self.catalog)
                .map(|scene| scene.bytes)
                .map_err(|error| match error {
                    CookSceneError::Opaque {
                        component, version, ..
                    } => DeliveryError::MissingComponentSchema {
                        id: asset.id,
                        path: asset.record.path().to_string(),
                        component: component.to_string(),
                        version: version.0,
                    },
                    error => asset.error(error),
                })
        })?;
        let dependencies = CookedScene::parse(&bytes)
            .map_err(|error| asset.error(error))?
            .asset_dependencies()
            .to_vec();
        for row in &expanded.document.entities {
            if let Some(sprite) = row
                .typed::<SpriteSource>()
                .map_err(|error| asset.error(error))?
            {
                if let Some(image) = sprite.image {
                    self.require_importer(image, IMAGE)?;
                }
                if let Some(material) = sprite.material {
                    self.require_importer(material, MATERIAL)?;
                }
            }
            if let Some(audio) = row
                .typed::<AudioClipSource>()
                .map_err(|error| asset.error(error))?
            {
                self.require_importer(audio.clip, AUDIO)?;
            }
            if let Some(map) = row
                .typed::<TilemapSource>()
                .map_err(|error| asset.error(error))?
            {
                self.require_importer(map.tileset, TILESET)?;
                links.tilemaps.push(TilemapReference {
                    scene: asset.id,
                    entity: row.id,
                    tileset: map.tileset,
                    largest_cell: map.cells.0.into_iter().max().unwrap_or(0),
                });
            }
            if let Some(animation) = row
                .typed::<SpriteAnimatorSource>()
                .map_err(|error| asset.error(error))?
            {
                self.require_importer(animation.set, SPRITE_ANIMATION)?;
                links
                    .sprite_animations
                    .entry(animation.set)
                    .or_default()
                    .push(SpriteAnimationReference {
                        scene: asset.id,
                        entity: row.id,
                        clip: animation.clip,
                    });
            }
            if let Some(animation) = row
                .typed::<AnimationSource>()
                .map_err(|error| asset.error(error))?
            {
                self.require_importer(animation.clip, PROPERTY_ANIMATION)?;
            }
        }
        Ok((bytes, dependencies, hit))
    }

    fn asset(&self, id: AssetId) -> Result<Source<'_>, DeliveryError> {
        let record = self
            .database
            .record_for_stable_id(id.into())
            .ok_or(DeliveryError::MissingAsset(id))?;
        let meta = record.meta().ok_or(DeliveryError::MissingAsset(id))?;
        Ok(Source { id, record, meta })
    }

    fn require_importer(
        &self,
        id: AssetId,
        expected: &'static str,
    ) -> Result<Source<'_>, DeliveryError> {
        let source = self.asset(id)?;
        if source.meta.importer() != expected {
            return Err(DeliveryError::AssetImporter {
                id,
                path: source.record.path().to_string(),
                expected,
                importer: source.meta.importer().to_owned(),
            });
        }
        Ok(source)
    }

    fn read(&self, source: Source<'_>, limit: usize) -> Result<Vec<u8>, DeliveryError> {
        let read = || -> io::Result<Vec<u8>> {
            let file =
                ProjectAssetSource::new(&self.source, &self.database).open_asset(source.id)?;
            let mut bytes = Vec::new();
            file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
            if bytes.len() > limit {
                return Err(io::Error::new(
                    io::ErrorKind::FileTooLarge,
                    format!("source exceeds {limit} bytes"),
                ));
            }
            Ok(bytes)
        };
        read().map_err(|error| source.error(error))
    }

    fn parse_document(
        &self,
        asset: Source<'_>,
        bytes: &[u8],
    ) -> Result<SceneDocument, DeliveryError> {
        SceneDocument::parse_with(asset.utf8(bytes)?, self.project_schemas.components())
            .map_err(|error| asset.error(error))
    }

    fn cached(
        &self,
        asset: Source<'_>,
        source: Vec<u8>,
        version: &str,
        produce: impl FnOnce(Vec<u8>) -> Result<Vec<u8>, DeliveryError>,
    ) -> Result<(Vec<u8>, bool), DeliveryError> {
        let key = ImportCacheKey::new(
            &source,
            asset.meta.as_ron().as_bytes(),
            version,
            &self.platform,
        );
        let mut miss = false;
        let bytes = self
            .cache
            .get_or_insert_with(key, || {
                miss = true;
                produce(source)
            })
            .map_err(|error| match error {
                ImportCacheError::Io(error) => asset.error(error),
                ImportCacheError::Produce(error) => error,
            })?;
        Ok((bytes, !miss))
    }
}

#[derive(Clone, Copy)]
struct Source<'a> {
    id: AssetId,
    record: &'a AssetRecord,
    meta: &'a AssetMeta,
}

impl Source<'_> {
    fn utf8<'a>(self, bytes: &'a [u8]) -> Result<&'a str, DeliveryError> {
        std::str::from_utf8(bytes).map_err(|error| self.error(error))
    }

    fn error(self, message: impl std::fmt::Display) -> DeliveryError {
        DeliveryError::Asset {
            id: self.id,
            path: self.record.path().to_string(),
            message: message.to_string(),
        }
    }
}

struct Payload {
    kind: NpakEntryKind,
    bytes: Vec<u8>,
    compression: NpakCompression,
}

pub(super) struct Pack(BTreeMap<AssetProductRef, Payload>);

impl Pack {
    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn write(&self, output: &mut (impl Seek + Write)) -> Result<(), NpakError> {
        let entries = self
            .0
            .iter()
            .map(|(&reference, payload)| {
                NpakInput::for_product(reference, payload.kind, &payload.bytes, payload.compression)
            })
            .collect::<Vec<_>>();
        write_npak(output, &entries)
    }
}

pub(super) fn host_platform() -> String {
    let environment = if cfg!(target_env = "msvc") {
        "msvc"
    } else if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        "native"
    };
    format!(
        "{}-{}-{environment}",
        std::env::consts::ARCH,
        std::env::consts::OS
    )
}
