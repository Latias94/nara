use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read as _, Seek, Write},
    path::{Path, PathBuf},
};

use nara_animation::PropertyAnimationClip;
use nara_asset::{
    AssetMeta, AssetPathScope, AssetProductRef, AssetRecord, AssetReferenceDemand, AssetScanError,
    AssetSourcePath, BAKED_SCENE_IMPORTER, ImportContext, ImportError, ImportedBundle,
    ImportedProduct, ImporterRegistry, PREFAB_IMPORTER, ProductCompression, ProjectAssetDatabase,
    RAW_IMPORTER, SCENE_IMPORTER, SHADER_LIB_IMPORTER,
    convex_hull::{ConvexHullSetAsset, convex_collision_kind},
    cook::{
        ImportCache, ImportCacheError, ImportCacheGcPolicy, ImportCacheKey, ImportCacheOptions,
    },
    cooked::{
        MAX_NPAK_ENTRIES, MAX_NPAK_LZ4_BYTES, NpakCompression, NpakEntryKind, NpakError, NpakInput,
        write_npak_with_paths,
    },
    fret::{FretAtlasAsset, FretAtlasPage},
    image::{ImageAsset, ImageExtent},
    model::{Material3dAsset, MeshAsset, MeshTopology, ModelAsset, SkeletonAsset, TextureUvSet},
    requires_cooked_importer,
    source::ProjectAssetSource,
    tilemap::TileSetAsset,
};
use nara_audio::{
    AudioCodec, AudioStreamPlayer, cooked_audio_fits_static_limit, validate_cooked_audio,
};
#[cfg(feature = "2d")]
use nara_core::Vec4;
use nara_core::{AssetId, EntityUuid, vfs::DirAssetSource};
#[cfg(feature = "3d")]
use nara_pbr_shader::Material3dShaderAsset;
use nara_reflect::ComponentSchemaCatalog;
#[cfg(feature = "2d")]
use nara_render_2d::material::SpriteMaterialAsset;
use nara_render_core::shader::validate_post_process_wgsl;
use nara_render_data::{
    FoliageField3dSource, IrradianceProbe3d, LightCookie3d, LightmapAtlas3d, LodGroup3d,
    Mesh2dSource, MultiMesh2d, MultiMesh3d, ParticleEmitter2d, SpriteMaterialData, Terrain3dSource,
    WorldUi3d, WorldUiSource,
    animation::{SpriteAnimationSet, validate_sprite_animation_clip},
};
use nara_scene::{
    authoring::{
        SceneDocument, TilemapSource,
        prefab::{PrefabError, PrefabOverrideError, expand_prefabs},
    },
    components::{Mesh3d, ModelScene3dSource, SpriteAnimatorSource, StandardMaterial},
    cook::{CookSceneError, PrefabCook, cook_flattened_scene},
    cooked::{CookedPrefab, CookedRegistry, CookedScene, PreparedScene, UnknownComponentPolicy},
};

use super::freshness::CookInputs;
use super::{
    CookPolicy, DeliveryError, DeliveryReport, ExportTarget, PSO_MANIFEST, PSO_MANIFEST_COOKED,
    check_stop,
};
use crate::preview::document_links;
use crate::project::resolve_delivery_asset;
use crate::schema::scene_schemas;
use nara_manifest::{DeliveryAsset, ProjectDelivery, ProjectPaths};

pub(super) use nara_asset::cook::host_import_target as host_platform;

pub(super) mod importers;
#[cfg(feature = "3d")]
pub(super) mod pso;

const DOCUMENT_LIMIT: usize = 64 * 1024 * 1024;
pub(super) const COOK_PAYLOAD_BYTES: usize = 512 * 1024 * 1024;

struct PackBudget {
    bytes: usize,
    entries: usize,
}

impl PackBudget {
    fn reserve(
        &mut self,
        source: Source<'_>,
        product: &ImportedProduct,
    ) -> Result<(), DeliveryError> {
        self.entries = self.entries.checked_sub(1).ok_or_else(|| {
            source.error(format!(
                "cooked pack entry budget exceeded at product {}",
                product.reference
            ))
        })?;
        self.bytes = self.bytes.checked_sub(product.bytes.len()).ok_or_else(|| {
            source.error(format!(
                "cooked pack payload byte budget exceeded at product {}",
                product.reference
            ))
        })?;
        Ok(())
    }
}

pub(super) struct Cooker {
    source: DirAssetSource,
    database: ProjectAssetDatabase,
    scope: AssetPathScope,
    catalog: ComponentSchemaCatalog,
    catalog_fingerprint: nara_reflect::CatalogFingerprint,
    cache: Option<ImportCache>,
    importers: ImporterRegistry,
    platform: String,
    cache_hits: usize,
    cache_misses: usize,
}

pub(super) struct DeliveryRoots {
    pub(super) scenes: Vec<AssetId>,
    pub(super) assets: Vec<AssetId>,
    pub(super) boot_assets: Vec<AssetId>,
}

struct TilemapReference {
    owner: AssetProductRef,
    entity: EntityUuid,
    tileset: AssetId,
    largest_cell: u16,
}

struct SpriteAnimationReference {
    owner: AssetProductRef,
    entity: EntityUuid,
    clip: String,
}

struct AudioStreamReference {
    owner: AssetProductRef,
    entity: EntityUuid,
    field: &'static str,
    clip: AssetId,
}

#[derive(Default)]
struct ProductLinks {
    #[cfg(feature = "3d")]
    pso: pso::PsoProducts,
    meshes: BTreeMap<AssetProductRef, MeshTopology>,
    models: BTreeMap<AssetProductRef, BTreeSet<(AssetProductRef, Option<AssetProductRef>)>>,
    tilemaps: Vec<TilemapReference>,
    tile_counts: BTreeMap<AssetProductRef, usize>,
    sprite_animations: BTreeMap<AssetId, Vec<SpriteAnimationReference>>,
    audio_streams: Vec<AudioStreamReference>,
    audio_products: BTreeMap<AssetProductRef, (AudioCodec, bool)>,
    product_kinds: Vec<(AssetProductRef, AssetProductRef, NpakEntryKind, bool)>,
    image_extents: BTreeMap<AssetProductRef, ImageExtent>,
    fret_atlas_pages: Vec<(AssetProductRef, usize, FretAtlasPage)>,
    skins: BTreeMap<(AssetProductRef, AssetProductRef, usize), AssetProductRef>,
    morphs: BTreeMap<(AssetProductRef, usize), (AssetProductRef, EntityUuid)>,
    mesh_morph_counts: BTreeMap<AssetProductRef, usize>,
    mesh_materials: BTreeMap<(AssetProductRef, AssetProductRef), AssetProductRef>,
    model_material_overrides: BTreeMap<(AssetProductRef, AssetProductRef), AssetProductRef>,
    model_colliders: BTreeMap<AssetProductRef, BTreeSet<AssetProductRef>>,
    mesh_uv_sets: BTreeMap<AssetProductRef, [bool; 2]>,
    material_uv_sets: BTreeMap<AssetProductRef, [bool; 2]>,
}

impl ProductLinks {
    fn record_draw(
        &mut self,
        owner: AssetProductRef,
        mesh: AssetProductRef,
        material: Option<AssetProductRef>,
    ) {
        #[cfg(feature = "3d")]
        self.pso.draws.insert((mesh, material));
        if let Some(material) = material {
            self.mesh_materials.entry((mesh, material)).or_insert(owner);
        }
    }

    fn require_primary(&mut self, owner: AssetProductRef, target: AssetId, kind: NpakEntryKind) {
        self.product_kinds
            .push((owner, AssetProductRef::primary(target), kind, true));
    }

    fn require_deferred_primary(
        &mut self,
        owner: AssetProductRef,
        target: AssetId,
        kind: NpakEntryKind,
    ) {
        self.product_kinds
            .push((owner, AssetProductRef::primary(target), kind, false));
    }
}

impl Cooker {
    pub(super) fn open(
        project: &Path,
        paths: &ProjectPaths,
        target: ExportTarget,
        policy: CookPolicy,
        project_schemas: ComponentSchemaCatalog,
        importers: ImporterRegistry,
    ) -> Result<Self, DeliveryError> {
        let root = AssetSourcePath::new(paths.assets.as_str())
            .map_err(|_| super::ProjectCheckError::AssetDirectory(paths.assets.clone()))?;
        let source = DirAssetSource::new(project)?;
        let scan = ProjectAssetDatabase::scan_read_only_with_options(
            &source,
            std::slice::from_ref(&root),
            &paths.into(),
        )?;
        // Unindexed files outside the delivery closure need no sidecars. A referenced source
        // must still resolve through the asset database. Collisions and bad sidecars are errors.
        for error in scan.errors {
            if !matches!(
                error,
                AssetScanError::MissingSidecar { .. }
                    | AssetScanError::AmbiguousImporter { .. }
                    | AssetScanError::UnsupportedDiscovery { .. }
            ) {
                return Err(error.into());
            }
        }
        let catalog = ComponentSchemaCatalog::from_components(scene_schemas(&project_schemas)?)?;
        let cache = policy
            .use_import_cache
            .then(|| ImportCache::new(source.root()).ok())
            .flatten()
            .map(ImportCache::best_effort);
        Ok(Self {
            source,
            database: scan.database,
            scope: AssetPathScope::under(root),
            catalog_fingerprint: catalog.fingerprint(),
            catalog,
            cache,
            importers,
            platform: target.platform(),
            cache_hits: 0,
            cache_misses: 0,
        })
    }

    pub(super) fn resolve_roots(
        &self,
        profile: &ProjectDelivery,
    ) -> Result<DeliveryRoots, DeliveryError> {
        let resolve = |field, assets: &[DeliveryAsset]| {
            assets
                .iter()
                .map(|asset| resolve_delivery_asset(&self.database, &self.scope, field, asset))
                .collect::<Result<Vec<_>, _>>()
        };
        let scenes = resolve("scenes", &profile.scenes)?
            .into_iter()
            .map(|id| {
                let source = self.asset(id)?;
                // Custom importers select their product kind when they run.
                if !matches!(
                    source.meta.importer(),
                    SCENE_IMPORTER | BAKED_SCENE_IMPORTER
                ) {
                    return Ok(id);
                }
                let asset = crate::source::IndexedAsset::new(source.record)
                    .ok_or(DeliveryError::MissingAsset(id))?;
                crate::source::resolve_scene_selection(&self.database, asset)
                    .map(|selection| selection.delivery_product.source_id())
                    .map_err(|error| source.error(error))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let boot_assets = resolve("boot_assets", &profile.boot_assets)?;
        let mut assets = resolve("assets", &profile.assets)?;
        assets.extend(&boot_assets);
        Ok(DeliveryRoots {
            scenes,
            assets,
            boot_assets,
        })
    }

    pub(super) fn build_pack(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        stop: &mut impl FnMut() -> bool,
    ) -> Result<Pack, DeliveryError> {
        self.build_pack_with_inputs(scenes, assets, None, stop)
    }

    pub(super) fn build_pack_with_inputs(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        inputs: Option<&mut CookInputs>,
        stop: &mut impl FnMut() -> bool,
    ) -> Result<Pack, DeliveryError> {
        self.build_pack_with_budget(
            scenes,
            assets,
            inputs,
            stop,
            PackBudget {
                bytes: COOK_PAYLOAD_BYTES,
                entries: MAX_NPAK_ENTRIES,
            },
        )
    }

    fn build_pack_with_budget(
        &mut self,
        scenes: &[AssetId],
        assets: &[AssetId],
        mut inputs: Option<&mut CookInputs>,
        stop: &mut impl FnMut() -> bool,
        mut budget: PackBudget,
    ) -> Result<Pack, DeliveryError> {
        let mut pending: BTreeMap<_, _> = scenes
            .iter()
            .chain(assets)
            .copied()
            .map(|id| (AssetProductRef::primary(id), None))
            .collect();
        let mut imported = BTreeSet::new();
        let mut pack = BTreeMap::new();
        let mut links = ProductLinks::default();
        for &id in scenes {
            links.require_primary(AssetProductRef::primary(id), id, NpakEntryKind::Scene);
        }
        while let Some((reference, owner)) = pending.pop_first() {
            check_stop(stop)?;
            let id = reference.source_id();
            if nara_scene::cooked::boot::uses_boot_index_id(reference) {
                return Err(NpakError::InvalidHeader(
                    "ordinary assets may not use the reserved scene boot index UUID",
                )
                .into());
            }
            if imported.insert(id) {
                let source = self.asset(id).map_err(|error| match error {
                    DeliveryError::MissingAsset(_) if owner.is_some() => {
                        self.missing_product(reference, owner)
                    }
                    error => error,
                })?;
                let (bundle, hit) = self.cook_asset(
                    source,
                    inputs.as_deref_mut(),
                    &mut ImportCacheOptions {
                        max_bytes: budget.bytes,
                        max_entries: budget.entries,
                        stop,
                    },
                )?;
                check_stop(stop)?;
                for product in bundle.products() {
                    budget.reserve(source, product)?;
                }
                for product in bundle.into_products() {
                    check_stop(stop)?;
                    let product_ref = product.reference;
                    let payload = self.pack_product(source, product, &mut links)?;
                    for dependency in payload.all_dependencies() {
                        if !pack.contains_key(&dependency) {
                            pending.entry(dependency).or_insert(Some(product_ref));
                        }
                    }
                    pack.insert(product_ref, payload);
                }
                self.cache_hits += usize::from(hit);
                self.cache_misses += usize::from(!hit);
            }
            if !pack.contains_key(&reference) {
                return Err(self.missing_product(reference, owner));
            }
        }
        // Every derived hull belongs to the same source bundle as its model node's linked mesh.
        // Traversal has imported those bundles. Attach the hulls to the scene or prefab that
        // requests collision so its segment closure includes them.
        let mut hull_links = BTreeSet::new();
        for (model, owners) in links.model_colliders {
            check_stop(stop)?;
            let Some(payload) = pack
                .get(&model)
                .filter(|payload| payload.kind == NpakEntryKind::Model)
            else {
                continue; // The model link already has a kind check below.
            };
            let asset = self.asset(model.source_id())?;
            let model =
                ModelAsset::from_cooked(&payload.bytes).map_err(|error| asset.error(error))?;
            let hulls: BTreeSet<_> = model
                .nodes()
                .iter()
                .filter(|node| {
                    node.primitives.iter().any(|primitive| {
                        links.meshes.get(&primitive.mesh) == Some(&MeshTopology::TriangleList)
                    })
                })
                .filter_map(|node| node.convex_hull_product())
                .collect();
            if hulls.is_empty() {
                return Err(asset.error("convex hull collision requires a triangle mesh"));
            }
            for owner in owners {
                hull_links.extend(hulls.iter().map(|&hull| (owner, hull)));
            }
        }
        let hull_kind = convex_collision_kind();
        let hull_links = hull_links
            .into_iter()
            .map(|(owner, hull)| (owner, hull, hull_kind, true));
        for (owner, reference, expected, immediate) in
            links.product_kinds.into_iter().chain(hull_links)
        {
            check_stop(stop)?;
            let actual = pack
                .get(&reference)
                .ok_or_else(|| self.missing_product(reference, Some(owner)))?
                .kind;
            if actual != expected {
                return Err(DeliveryError::WrongProductKind {
                    owner,
                    reference,
                    expected,
                    actual,
                });
            }
            if immediate
                && owner != reference
                && let Some(payload) = pack.get_mut(&owner)
                && !payload.dependencies.contains(&reference)
            {
                payload.dependencies.push(reference);
            }
        }
        for ((model, material), owner) in links.model_material_overrides {
            check_stop(stop)?;
            #[cfg(feature = "3d")]
            links.pso.model_overrides.insert((model, material));
            if let Some(primitives) = links.models.get(&model) {
                for &(mesh, _) in primitives {
                    links
                        .mesh_materials
                        .entry((mesh, material))
                        .or_insert(owner);
                }
            }
        }
        for ((mesh, material), owner) in links.mesh_materials {
            check_stop(stop)?;
            let provided = links
                .mesh_uv_sets
                .get(&mesh)
                .ok_or_else(|| self.missing_product(mesh, Some(owner)))?;
            let required = links
                .material_uv_sets
                .get(&material)
                .ok_or_else(|| self.missing_product(material, Some(owner)))?;
            for (set, (&provided, &required)) in provided.iter().zip(required).enumerate() {
                if required && !provided {
                    return Err(self.asset(owner.source_id())?.error(format!(
                        "product {owner} mesh {mesh} lacks UV set {set} required by material {material}"
                    )));
                }
            }
        }
        for (owner, index, page) in links.fret_atlas_pages {
            check_stop(stop)?;
            let actual = links
                .image_extents
                .get(&page.image)
                .ok_or_else(|| self.missing_product(page.image, Some(owner)))?;
            if *actual != page.size {
                return Err(self.asset(owner.source_id())?.error(format!(
                    "Fret atlas {owner} page {index} declares {}x{} for image {}, whose cooked extent is {}x{}",
                    page.size.width, page.size.height, page.image, actual.width, actual.height
                )));
            }
        }
        for ((mesh, weights), (owner, node)) in links.morphs {
            check_stop(stop)?;
            let targets = links.mesh_morph_counts.get(&mesh).copied().unwrap_or(0);
            if weights != targets {
                return Err(self.asset(owner.source_id())?.error(format!(
                    "model {owner} node {node} provides {weights} morph weights for mesh {mesh} with {targets} targets"
                )));
            }
        }
        let mut skeletons = BTreeMap::new();
        for ((mesh, skeleton, joints), owner) in links.skins {
            check_stop(stop)?;
            let payload = |reference| {
                pack.get(&reference)
                    .map(|payload| payload.bytes.as_slice())
                    .ok_or_else(|| self.missing_product(reference, Some(owner)))
            };
            let asset = self.asset(owner.source_id())?;
            let skeleton = match skeletons.entry(skeleton) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                    SkeletonAsset::from_cooked(payload(skeleton)?)
                        .map_err(|error| asset.error(error))?,
                ),
            };
            if skeleton.joints().len() != joints {
                return Err(asset.error(format!(
                    "model {owner} binds {joints} joint nodes to a skeleton with {} joints",
                    skeleton.joints().len(),
                )));
            }
            MeshAsset::from_cooked(payload(mesh)?)
                .and_then(|mesh| mesh.validate_skin(skeleton).map_err(Into::into))
                .map_err(|error| {
                    asset.error(format!(
                        "invalid skinned mesh {mesh} in model {owner}: {error}"
                    ))
                })?;
        }
        for map in links.tilemaps {
            let tileset = AssetProductRef::primary(map.tileset);
            let tiles = *links
                .tile_counts
                .get(&tileset)
                .ok_or_else(|| self.missing_product(tileset, Some(map.owner)))?;
            if usize::from(map.largest_cell) > tiles {
                return Err(self.asset(map.owner.source_id())?.error(format!(
                    "tilemap on {} in product {} selects tile {} from tileset '{}' with {tiles} tiles",
                    map.entity, map.owner, map.largest_cell, map.tileset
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
                    return Err(self
                        .asset(reference.owner.source_id())?
                        .error(format!("{error} in product {}", reference.owner)));
                }
            }
        }
        for stream in links.audio_streams {
            check_stop(stop)?;
            let clip = AssetProductRef::primary(stream.clip);
            let (codec, _) = *links
                .audio_products
                .get(&clip)
                .ok_or_else(|| self.missing_product(clip, Some(stream.owner)))?;
            if !matches!(codec, AudioCodec::OggVorbis | AudioCodec::Opus) {
                return Err(self.asset(stream.owner.source_id())?.error(format!(
                    "AudioStreamPlayer on {} field '{}' in product {} requires Ogg Vorbis or Opus audio, got {codec:?} from '{}'",
                    stream.entity, stream.field, stream.owner, stream.clip
                )));
            }
        }
        for (&owner, payload) in &pack {
            check_stop(stop)?;
            for &dependency in &payload.dependencies {
                if let Some(&(_, false)) = links.audio_products.get(&dependency) {
                    return Err(self.asset(owner.source_id())?.error(format!(
                        "product {owner} requires audio {dependency} as an immediate static clip, exceeding the static PCM limit"
                    )));
                }
            }
        }
        if self.cache_misses > 0
            && let Some(cache) = &self.cache
        {
            let _ = cache.prune(ImportCacheGcPolicy::default());
        }
        #[cfg(feature = "3d")]
        let (pso_manifest, pso_manifest_cooked) = {
            let pso = links
                .pso
                .manifest(&links.meshes, &links.models, &pack, stop)?;
            (
                Some(pso::encode_pso_manifest_json(&pso)?),
                Some(pso.encode_cooked()),
            )
        };
        #[cfg(not(feature = "3d"))]
        let (pso_manifest, pso_manifest_cooked) = (None, None);
        let paths = pack
            .keys()
            .filter(|key| key.is_primary())
            .map(|key| {
                let id = key.source_id();
                let source = self.asset(id)?;
                let path = self
                    .scope
                    .relative_path(source.record.path())
                    .ok_or_else(|| source.error("cooked source is outside the asset root"))?;
                let path = AssetSourcePath::new(path).map_err(|error| source.error(error))?;
                Ok((id, path))
            })
            .collect::<Result<_, DeliveryError>>()?;
        Ok(Pack {
            products: pack,
            paths,
            pso_manifest,
            pso_manifest_cooked,
        })
    }

    pub(super) fn report(
        &self,
        archive: PathBuf,
        executable: Option<PathBuf>,
        bytes: u64,
        assets: usize,
    ) -> DeliveryReport {
        DeliveryReport {
            pso_manifest: cfg!(feature = "3d").then(|| archive.with_file_name(PSO_MANIFEST)),
            pso_manifest_cooked: cfg!(feature = "3d")
                .then(|| archive.with_file_name(PSO_MANIFEST_COOKED)),
            archive,
            segmented: None,
            executable,
            web_wasm: None,
            build: None,
            assets,
            bytes,
            cache_hits: self.cache_hits,
            cache_misses: self.cache_misses,
        }
    }

    fn cook_asset(
        &self,
        asset: Source<'_>,
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(ImportedBundle, bool), DeliveryError> {
        let importer = asset.meta.importer();
        // Scene documents need the project Schema catalog and prefab graph before wire encoding.
        if importer == SCENE_IMPORTER {
            let (bytes, hit) = self.cook_scene(asset, inputs.as_deref_mut(), options)?;
            return Ok((
                ImportedBundle::primary_only(asset.id, NpakEntryKind::Scene, bytes, Vec::new()),
                hit,
            ));
        }
        if importer == PREFAB_IMPORTER {
            let (bytes, hit) = self.cook_prefab(asset, inputs.as_deref_mut(), options)?;
            return Ok((
                ImportedBundle::primary_only(asset.id, NpakEntryKind::Prefab, bytes, Vec::new()),
                hit,
            ));
        }
        if importer == SHADER_LIB_IMPORTER {
            return Err(asset
                .error("shader library modules are compiled through entry shaders during Cook"));
        }
        if importer == RAW_IMPORTER && requires_cooked_importer(asset.record.path()) {
            return Err(asset.error("authoring files require a cooked importer"));
        }
        let adapter = self
            .importers
            .resolve(asset.meta)
            .map_err(|error| asset.error(error))?;
        let bytes = self.read(asset, adapter.source_limit(), inputs.as_deref_mut())?;
        let source = ProjectAssetSource::new(&self.source, &self.database);
        let context = ImportContext::new(asset.meta, &self.platform);
        let context = if adapter.uses_source_path() {
            context.with_project_source(&source, self.scope.clone())
        } else {
            context.with_source(&source)
        };
        let (bundle, dependencies, hit) = match &self.cache {
            Some(cache) => cache
                .get_or_import_bundle_bounded(&self.importers, &bytes, &context, options)
                .map_err(|error| match error {
                    ImportCacheError::Io(error) => asset.cache_error(error),
                    ImportCacheError::Produce(error) => asset.import_error(error),
                })?,
            None => self
                .importers
                .import_with_dependencies(&bytes, &context)
                .map(|(bundle, dependencies)| (bundle, dependencies, false))
                .map_err(|error| asset.import_error(error))?,
        };
        if let Some(inputs) = inputs {
            inputs.record_dependencies(asset.record.path(), dependencies.as_ref());
        }
        Ok((bundle, hit))
    }

    fn pack_product(
        &self,
        asset: Source<'_>,
        product: ImportedProduct,
        links: &mut ProductLinks,
    ) -> Result<Payload, DeliveryError> {
        let ImportedProduct {
            reference,
            kind,
            bytes,
            mut dependencies,
            compression,
        } = product;
        let mut deferred_dependencies = Vec::new();
        let mut linked = Vec::new();
        let mut compress = bytes.len() >= 1_024;
        match kind {
            NpakEntryKind::Scene => {
                let scene = CookedScene::parse(&bytes).map_err(|error| asset.error(error))?;
                dependencies.extend_from_slice(scene.asset_dependencies());
                deferred_dependencies.extend_from_slice(scene.deferred_asset_dependencies());
                let prepared = scene
                    .prepare_with_policy(&link_registry(asset)?, UnknownComponentPolicy::Skip)
                    .map_err(|error| asset.error(error))?;
                record_component_links(asset, reference, &prepared, links)?;
            }
            NpakEntryKind::Prefab => {
                let prefab = CookedPrefab::parse(&bytes).map_err(|error| asset.error(error))?;
                dependencies.extend_from_slice(prefab.asset_dependencies());
                deferred_dependencies.extend_from_slice(prefab.deferred_asset_dependencies());
                let prepared = prefab
                    .prepare_template(&link_registry(asset)?, UnknownComponentPolicy::Skip)
                    .map_err(|error| asset.error(error))?;
                record_component_links(asset, reference, &prepared, links)?;
            }
            NpakEntryKind::Image => {
                let image = ImageAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
                links.image_extents.insert(reference, image.extent());
            }
            #[cfg(feature = "2d")]
            NpakEntryKind::Shader => {
                let shader = asset.utf8(&bytes)?;
                SpriteMaterialAsset::new(reference.source_id(), Vec4::ONE)
                    .and_then(|material| material.bind(shader))
                    .map_err(|error| asset.error(error))?;
            }
            #[cfg(not(feature = "2d"))]
            NpakEntryKind::Shader => {
                return Err(asset.error("sprite shader products require the 2d Cook feature"));
            }
            NpakEntryKind::PostProcessShader => {
                validate_post_process_wgsl(asset.utf8(&bytes)?)
                    .map_err(|error| asset.error(error))?;
            }
            NpakEntryKind::FretBundle => {
                let document = nara_asset::fret::FretDocumentAsset::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
                nara_ui::load_fret_blueprint(&document).map_err(|error| asset.error(error))?;
                linked.extend(document.dependencies());
            }
            NpakEntryKind::FretAtlas => {
                let atlas =
                    FretAtlasAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
                links.fret_atlas_pages.extend(
                    atlas
                        .pages()
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(index, page)| (reference, index, page)),
                );
                linked.extend(atlas.dependencies());
            }
            NpakEntryKind::FretShader => {
                nara_ui::authoring::validate_fret_shader(asset.utf8(&bytes)?)
                    .map_err(|error| asset.error(error))?;
            }
            NpakEntryKind::Material => {
                let material =
                    SpriteMaterialData::from_cooked(&bytes).map_err(|error| asset.error(error))?;
                linked.push((
                    AssetProductRef::primary(material.shader()),
                    NpakEntryKind::Shader,
                ));
            }
            NpakEntryKind::Raw => {}
            NpakEntryKind::Custom(_) => {
                if kind == convex_collision_kind() {
                    ConvexHullSetAsset::from_cooked(&bytes).map_err(|error| {
                        asset.error(format!("convex collision product {reference}: {error}"))
                    })?;
                }
                compress = true;
            }
            NpakEntryKind::Audio => {
                let codec = validate_cooked_audio(&bytes).map_err(|error| asset.error(error))?;
                let static_eligible =
                    cooked_audio_fits_static_limit(&bytes).map_err(|error| asset.error(error))?;
                links
                    .audio_products
                    .insert(reference, (codec, static_eligible));
                compress = matches!(codec, AudioCodec::PcmWav);
            }
            NpakEntryKind::Font => {
                nara_ui::FontFace::validate_bytes(&bytes, 0).map_err(|error| asset.error(error))?;
                compress = true;
            }
            NpakEntryKind::TileSet => {
                let tileset =
                    TileSetAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
                linked.push((
                    AssetProductRef::primary(tileset.image),
                    NpakEntryKind::Image,
                ));
                links.tile_counts.insert(reference, tileset.tiles.len());
            }
            NpakEntryKind::SpriteAnimation => {
                SpriteAnimationSet::from_cooked(&bytes).map_err(|error| asset.error(error))?;
            }
            NpakEntryKind::PropertyAnimation => {
                PropertyAnimationClip::from_cooked(&bytes).map_err(|error| asset.error(error))?;
            }
            NpakEntryKind::AnimationGraph => {
                let graph = nara_animation::graph::CookedAnimationGraph::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
                linked.extend(
                    graph
                        .clip_dependencies()
                        .iter()
                        .map(|&clip| (clip, NpakEntryKind::PropertyAnimation)),
                );
            }
            NpakEntryKind::NavMesh2d => {
                #[cfg(feature = "2d")]
                nara_nav::NavMesh2dAsset::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
                #[cfg(not(feature = "2d"))]
                return Err(asset.error("2D navigation requires the `2d` Cook feature"));
            }
            NpakEntryKind::NavMesh3d => {
                #[cfg(feature = "3d")]
                nara_nav::NavMesh3dAsset::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
                #[cfg(not(feature = "3d"))]
                return Err(asset.error("3D navigation requires the `3d` Cook feature"));
            }
            NpakEntryKind::Heightfield => {
                nara_asset::Heightfield3dAsset::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
            }
            NpakEntryKind::Mesh => {
                let mesh = MeshAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
                links.meshes.insert(reference, mesh.topology());
                let attributes = mesh.attributes();
                links.mesh_uv_sets.insert(
                    reference,
                    [
                        attributes.tex_coords_0.is_some(),
                        attributes.tex_coords_1.is_some(),
                    ],
                );
                if !mesh.morph_targets().is_empty() {
                    links
                        .mesh_morph_counts
                        .insert(reference, mesh.morph_targets().len());
                }
            }
            NpakEntryKind::Skeleton => {
                SkeletonAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
            }
            NpakEntryKind::Model => {
                let model = ModelAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
                for node in model.nodes() {
                    for primitive in &node.primitives {
                        links
                            .models
                            .entry(reference)
                            .or_default()
                            .insert((primitive.mesh, primitive.material));
                        if let Some(material) = primitive.material {
                            links
                                .mesh_materials
                                .entry((primitive.mesh, material))
                                .or_insert(reference);
                        }
                        if let Some(skin) = &node.skin {
                            links
                                .skins
                                .entry((primitive.mesh, skin.skeleton, skin.joints.len()))
                                .or_insert(reference);
                        }
                        if let Some(weights) = &node.morph_weights {
                            links
                                .morphs
                                .entry((primitive.mesh, weights.len()))
                                .or_insert((reference, node.id));
                        }
                    }
                }
                linked.extend(model.dependencies());
            }
            NpakEntryKind::Material3d => {
                let material =
                    Material3dAsset::from_cooked(&bytes).map_err(|error| asset.error(error))?;
                #[cfg(feature = "3d")]
                links
                    .pso
                    .materials
                    .insert(reference, material.descriptor().into());
                links
                    .material_uv_sets
                    .insert(reference, material_uv_sets(&material));
                linked.extend(material.dependencies());
            }
            #[cfg(feature = "3d")]
            NpakEntryKind::Material3dShader => {
                let shader = Material3dShaderAsset::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
                links
                    .pso
                    .shaders
                    .insert(reference, shader.compiled().into());
            }
            #[cfg(not(feature = "3d"))]
            NpakEntryKind::Material3dShader => {
                return Err(asset.error("3D shader products require the 3d Cook feature"));
            }
            NpakEntryKind::LocalizationCatalog => {
                nara_content::loc::LocalizationCatalog::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
            }
            NpakEntryKind::DataTable => {
                let table = nara_content::table::DataTableAsset::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
                for &target in table.asset_dependencies() {
                    if target == reference {
                        return Err(asset.error(format!("product {reference} links to itself")));
                    }
                    dependencies.push(target);
                }
            }
            NpakEntryKind::AudioMix => {
                nara_audio::AudioMixAsset::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
            }
            NpakEntryKind::Timeline => {
                let timeline = nara_animation::timeline::TimelineAsset::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
                linked.extend(
                    timeline
                        .asset_dependencies()
                        .iter()
                        .map(|&clip| (clip, NpakEntryKind::Audio)),
                );
            }
            NpakEntryKind::Mesh2d => {
                nara_render_data::mesh2d::Mesh2dAsset::from_cooked(&bytes)
                    .map_err(|error| asset.error(error))?;
            }
        }
        for (target, expected) in linked {
            if target == reference {
                return Err(asset.error(format!("product {reference} links to itself")));
            }
            dependencies.push(target);
            links
                .product_kinds
                .push((reference, target, expected, true));
        }
        let compression = match compression {
            ProductCompression::None => NpakCompression::None,
            ProductCompression::Lz4 => NpakCompression::Lz4,
            ProductCompression::Zstd => NpakCompression::Zstd,
            ProductCompression::Auto if !compress => NpakCompression::None,
            ProductCompression::Auto if bytes.len() <= MAX_NPAK_LZ4_BYTES => NpakCompression::Lz4,
            ProductCompression::Auto => NpakCompression::Zstd,
        };
        Ok(Payload {
            kind,
            bytes,
            compression,
            dependencies,
            deferred_dependencies,
        })
    }

    fn cook_scene(
        &self,
        asset: Source<'_>,
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(Vec<u8>, bool), DeliveryError> {
        let source = self.read(asset, DOCUMENT_LIMIT, inputs.as_deref_mut())?;
        let scene = self.parse_document(asset, &source)?;
        let mut prefab_inputs = BTreeMap::new();
        let expanded = expand_prefabs(&scene, &self.catalog, |id| {
            self.read_prefab(id, &mut prefab_inputs, inputs.as_deref_mut())
        })
        .map_err(|error| asset.prefab_error(error))?;
        let version = self.document_cache_version("nara.scene.nscn.v1", prefab_inputs);
        self.cached(
            asset,
            &source,
            &version,
            NpakEntryKind::Scene,
            options,
            || {
                cook_flattened_scene(&expanded.document, &self.catalog)
                    .map(|scene| scene.bytes)
                    .map_err(|error| asset.cook_error(error))
            },
        )
    }

    fn cook_prefab(
        &self,
        asset: Source<'_>,
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(Vec<u8>, bool), DeliveryError> {
        let source = self.read(asset, DOCUMENT_LIMIT, inputs.as_deref_mut())?;
        let prefab = self.parse_document(asset, &source)?;
        let mut prefab_inputs = BTreeMap::new();
        let prepared = PrefabCook::prepare(asset.id, &prefab, &self.catalog, |id| {
            self.read_prefab(id, &mut prefab_inputs, inputs.as_deref_mut())
        })
        .map_err(|error| asset.cook_error(error))?;
        let version = self.document_cache_version("nara.prefab.nprf.v1", prefab_inputs);
        self.cached(
            asset,
            &source,
            &version,
            NpakEntryKind::Prefab,
            options,
            || {
                prepared
                    .encode()
                    .map(|prefab| prefab.bytes)
                    .map_err(|error| asset.cook_error(error))
            },
        )
    }

    fn read_prefab(
        &self,
        id: AssetId,
        inputs: &mut BTreeMap<AssetId, blake3::Hash>,
        cook_inputs: Option<&mut CookInputs>,
    ) -> Result<SceneDocument, DeliveryError> {
        let prefab = self.require_importer(id, PREFAB_IMPORTER)?;
        let source = self.read(prefab, DOCUMENT_LIMIT, cook_inputs)?;
        let mut fingerprint = blake3::Hasher::new();
        fingerprint.update(blake3::hash(&source).as_bytes());
        fingerprint.update(blake3::hash(prefab.meta.as_ron().as_bytes()).as_bytes());
        inputs.insert(id, fingerprint.finalize());
        self.parse_document(prefab, &source)
    }

    fn document_cache_version(
        &self,
        version: &str,
        prefab_inputs: BTreeMap<AssetId, blake3::Hash>,
    ) -> String {
        let mut fingerprint = blake3::Hasher::new();
        fingerprint.update(self.catalog_fingerprint.as_bytes());
        for (id, hash) in prefab_inputs {
            fingerprint.update(id.as_uuid().as_bytes());
            fingerprint.update(hash.as_bytes());
        }
        format!("{version}.{}", fingerprint.finalize().to_hex())
    }

    fn missing_product(
        &self,
        reference: AssetProductRef,
        owner: Option<AssetProductRef>,
    ) -> DeliveryError {
        let source_path = |product: AssetProductRef| {
            self.database
                .record_for_stable_id(product.source_id())
                .map(|record| record.path().to_string())
        };
        DeliveryError::MissingProduct {
            reference,
            source_path: source_path(reference),
            owner,
            owner_path: owner.and_then(source_path),
        }
    }

    fn asset(&self, id: AssetId) -> Result<Source<'_>, DeliveryError> {
        let record = self
            .database
            .record_for_stable_id(id)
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

    fn read(
        &self,
        source: Source<'_>,
        limit: usize,
        cook_inputs: Option<&mut CookInputs>,
    ) -> Result<Vec<u8>, DeliveryError> {
        let file = ProjectAssetSource::new(&self.source, &self.database)
            .open_verified_asset(source.id)
            .map_err(|error| {
                if crate::diagnostics::is_import_io_failure(&error) {
                    source.io_error(error)
                } else {
                    source.error(error)
                }
            })?;
        let mut bytes = Vec::new();
        file.take((limit as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| source.io_error(error))?;
        if bytes.len() > limit {
            return Err(source.error(format!("source exceeds {limit} bytes")));
        }
        // A lighting bake reads geometry and image products. Its own generated scene can be
        // replaced between bakes without invalidating the inputs to those products.
        if let Some(cook_inputs) = cook_inputs
            && source.meta.importer() != BAKED_SCENE_IMPORTER
        {
            let sidecar = source.meta.as_ron();
            cook_inputs.record_source(source.record.path(), source.id, sidecar, &bytes);
        }
        Ok(bytes)
    }

    fn parse_document(
        &self,
        asset: Source<'_>,
        bytes: &[u8],
    ) -> Result<SceneDocument, DeliveryError> {
        SceneDocument::parse_with(asset.utf8(bytes)?, self.catalog.components())
            .map_err(|error| asset.error(error))
    }

    fn cached(
        &self,
        asset: Source<'_>,
        source: &[u8],
        version: &str,
        kind: NpakEntryKind,
        options: &mut ImportCacheOptions<'_>,
        produce: impl FnOnce() -> Result<Vec<u8>, DeliveryError>,
    ) -> Result<(Vec<u8>, bool), DeliveryError> {
        let key = ImportCacheKey::new(
            source,
            asset.meta.as_ron().as_bytes(),
            version,
            &self.platform,
        );
        let mut miss = false;
        let produce = || {
            miss = true;
            let bytes = produce()?;
            ImportedBundle::new(
                ImportedProduct::new(AssetProductRef::primary(asset.id), kind, bytes, Vec::new()),
                Vec::new(),
            )
            .map_err(|error| asset.error(error))
        };
        let bundle = match &self.cache {
            Some(cache) => cache
                .get_or_insert_bundle_bounded(key, produce, options)
                .map_err(|error| match error {
                    ImportCacheError::Io(error) => asset.cache_error(error),
                    ImportCacheError::Produce(error) => error,
                })?,
            None => produce()?,
        };
        if bundle.source_id() != asset.id
            || bundle.primary().kind != kind
            || !bundle.primary().dependencies.is_empty()
            || !bundle.subproducts().is_empty()
        {
            return Err(asset.error("cached bundle does not match the requested single product"));
        }
        let primary = bundle
            .into_products()
            .next()
            .ok_or_else(|| asset.error("cached bundle is missing its primary product"))?;
        Ok((primary.bytes, !miss))
    }
}

fn link_registry(asset: Source<'_>) -> Result<CookedRegistry, DeliveryError> {
    let mut registry = document_links::registry().map_err(|error| asset.error(error))?;
    registry
        .register::<AudioStreamPlayer>()
        .and_then(|registry| registry.register::<LightmapAtlas3d>())
        .and_then(|registry| registry.register::<IrradianceProbe3d>())
        .and_then(|registry| registry.register::<LodGroup3d>())
        .and_then(|registry| registry.register::<Mesh2dSource>())
        .and_then(|registry| registry.register::<MultiMesh2d>())
        .and_then(|registry| registry.register::<MultiMesh3d>())
        .and_then(|registry| registry.register::<LightCookie3d>())
        .and_then(|registry| registry.register::<WorldUi3d>())
        .and_then(|registry| registry.register::<ParticleEmitter2d>())
        .and_then(|registry| registry.register::<Terrain3dSource>())
        .and_then(|registry| registry.register::<FoliageField3dSource>())
        .map_err(|error| asset.error(error))?;
    Ok(registry)
}

fn record_component_links(
    asset: Source<'_>,
    owner: AssetProductRef,
    prepared: &PreparedScene<'_>,
    links: &mut ProductLinks,
) -> Result<(), DeliveryError> {
    for row in prepared.rows() {
        document_links::visit_component_links(&row, |reference, kind, demand| {
            links.product_kinds.push((
                owner,
                reference,
                kind,
                demand == AssetReferenceDemand::Immediate,
            ));
        });
        let terrain = row.get::<Terrain3dSource>();
        for heightfield in [
            terrain.and_then(|source| source.heightfield),
            row.get::<FoliageField3dSource>()
                .and_then(|source| source.heightfield),
        ]
        .into_iter()
        .flatten()
        {
            links
                .product_kinds
                .push((owner, heightfield, NpakEntryKind::Heightfield, true));
        }
        if let Some(terrain) = terrain {
            for layer in &terrain.settings.layers {
                for texture in [
                    layer.base_color_texture,
                    layer.normal_texture,
                    layer.roughness_ao_texture,
                ]
                .into_iter()
                .flatten()
                {
                    links
                        .product_kinds
                        .push((owner, texture, NpakEntryKind::Image, true));
                }
            }
        }
        let material = row
            .get::<StandardMaterial>()
            .and_then(|source| source.0.product_ref());
        if let Some(mesh) = row.get::<Mesh3d>().and_then(|mesh| mesh.0.product_ref()) {
            links.record_draw(owner, mesh, material);
        }
        if let Some(multi) = row.get::<MultiMesh3d>() {
            if let Some(mesh) = multi.mesh.product_ref() {
                links
                    .product_kinds
                    .push((owner, mesh, NpakEntryKind::Mesh, true));
                links.record_draw(
                    owner,
                    mesh,
                    multi
                        .material
                        .as_ref()
                        .and_then(nara_asset::AssetSlot::product_ref)
                        .or(material),
                );
            }
            if let Some(material) = multi
                .material
                .as_ref()
                .and_then(nara_asset::AssetSlot::product_ref)
            {
                links
                    .product_kinds
                    .push((owner, material, NpakEntryKind::Material3d, true));
            }
        }
        if let Some(image) = row
            .get::<LightCookie3d>()
            .and_then(|cookie| cookie.texture.as_ref()?.product_ref())
        {
            links
                .product_kinds
                .push((owner, image, NpakEntryKind::Image, true));
        }
        if let Some(model) = row.get::<ModelScene3dSource>() {
            if let Some(material) = model.material {
                links
                    .model_material_overrides
                    .entry((model.model, material))
                    .or_insert(owner);
            }
            if model.uses_convex_hull_set() {
                links
                    .model_colliders
                    .entry(model.model)
                    .or_default()
                    .insert(owner);
            }
        }
        if let Some(stream) = row.get::<AudioStreamPlayer>()
            && let Some(clip) = stream.clip
        {
            links.require_deferred_primary(owner, clip, NpakEntryKind::Audio);
            links.audio_streams.push(AudioStreamReference {
                owner,
                entity: row.id(),
                field: "clip",
                clip,
            });
        }
        if let Some(lod) = row.get::<LodGroup3d>() {
            for level in &lod.levels {
                let override_material = level
                    .material
                    .as_ref()
                    .and_then(nara_asset::AssetSlot::product_ref);
                if let Some(mesh) = level.mesh.product_ref() {
                    links.record_draw(owner, mesh, override_material.or(material));
                    links
                        .product_kinds
                        .push((owner, mesh, NpakEntryKind::Mesh, true));
                }
                if let Some(material) = override_material {
                    links
                        .product_kinds
                        .push((owner, material, NpakEntryKind::Material3d, true));
                }
            }
        }
        if let Some(ui) = row.get::<WorldUi3d>()
            && let WorldUiSource::Document {
                asset: document, ..
            } = &ui.source
        {
            links
                .product_kinds
                .push((owner, *document, NpakEntryKind::FretBundle, true));
        }
        if let Some(particles) = row.get::<ParticleEmitter2d>()
            && let Some(texture) = particles.config.texture
        {
            links
                .product_kinds
                .push((owner, texture, NpakEntryKind::Image, true));
        }
        if let Some(mesh) = row.get::<Mesh2dSource>() {
            links
                .product_kinds
                .push((owner, mesh.mesh, NpakEntryKind::Mesh2d, true));
            if let Some(texture) = mesh.texture {
                links
                    .product_kinds
                    .push((owner, texture, NpakEntryKind::Image, true));
            }
        }
        if let Some(mesh) = row.get::<MultiMesh2d>() {
            for image in [
                mesh.texture
                    .as_ref()
                    .and_then(nara_asset::TextureRef::product_ref),
                mesh.normal_map
                    .as_ref()
                    .and_then(nara_asset::AssetSlot::product_ref),
            ]
            .into_iter()
            .flatten()
            {
                links
                    .product_kinds
                    .push((owner, image, NpakEntryKind::Image, true));
            }
        }
        if let Some(map) = row.get::<TilemapSource>() {
            map.validate().map_err(|error| {
                asset.error(format!(
                    "invalid tilemap on {} in product {owner}: {error}",
                    row.id()
                ))
            })?;
            links.tilemaps.push(TilemapReference {
                owner,
                entity: row.id(),
                tileset: map.tileset,
                largest_cell: map.cells.0.iter().copied().max().unwrap_or(0),
            });
        }
        if let Some(animation) = row.get::<SpriteAnimatorSource>() {
            links
                .sprite_animations
                .entry(animation.set)
                .or_default()
                .push(SpriteAnimationReference {
                    owner,
                    entity: row.id(),
                    clip: animation.clip.clone(),
                });
        }
    }
    Ok(())
}

fn material_uv_sets(material: &Material3dAsset) -> [bool; 2] {
    let mut sets = [false; 2];
    for texture in material
        .descriptor()
        .texture_slots()
        .into_iter()
        .filter_map(|(_, slot)| slot)
    {
        match texture.uv_set {
            TextureUvSet::Uv0 => sets[0] = true,
            TextureUvSet::Uv1 => sets[1] = true,
        }
    }
    sets
}

#[derive(Clone, Copy)]
struct Source<'a> {
    id: AssetId,
    record: &'a AssetRecord,
    meta: &'a AssetMeta,
}

impl Source<'_> {
    fn utf8(self, bytes: &[u8]) -> Result<&str, DeliveryError> {
        std::str::from_utf8(bytes).map_err(|error| self.error(error))
    }

    fn error(self, message: impl std::fmt::Display) -> DeliveryError {
        DeliveryError::Asset {
            id: self.id,
            path: self.record.path().to_string(),
            message: message.to_string(),
        }
    }

    fn io_error(self, source: io::Error) -> DeliveryError {
        DeliveryError::AssetIo {
            id: self.id,
            path: self.record.path().to_string(),
            source,
        }
    }

    fn cache_error(self, source: io::Error) -> DeliveryError {
        match source.kind() {
            io::ErrorKind::Interrupted => DeliveryError::Interrupted,
            // The cache reader enforces the cook's product and byte budgets.
            io::ErrorKind::FileTooLarge => self.error(source),
            _ => self.io_error(source),
        }
    }

    fn import_error(self, source: ImportError) -> DeliveryError {
        if crate::diagnostics::import_tool_error(&source) {
            DeliveryError::AssetImport {
                id: self.id,
                path: self.record.path().to_string(),
                source: Box::new(source),
            }
        } else {
            self.error(source)
        }
    }

    fn cook_error(self, error: CookSceneError) -> DeliveryError {
        match error {
            CookSceneError::Prefab(error) => self.prefab_error(error),
            CookSceneError::Opaque {
                component, version, ..
            } => DeliveryError::MissingComponentSchema {
                id: self.id,
                path: self.record.path().to_string(),
                component: component.to_string(),
                version: version.0,
            },
            error => self.error(error),
        }
    }

    fn prefab_error(self, error: PrefabError) -> DeliveryError {
        if let PrefabError::Override {
            source:
                PrefabOverrideError::OpaqueComponent(component)
                | PrefabOverrideError::MissingSchema(component),
            ..
        } = &error
        {
            return DeliveryError::MissingPrefabSchema {
                id: self.id,
                path: self.record.path().to_string(),
                component: component.to_string(),
                source: Box::new(error),
            };
        }
        error.into()
    }
}

pub(super) struct Payload {
    pub(super) kind: NpakEntryKind,
    pub(super) bytes: Vec<u8>,
    pub(super) compression: NpakCompression,
    /// Immediate activation dependencies (used for segment grouping and manifest prefetch edges).
    pub(super) dependencies: Vec<AssetProductRef>,
    /// Deferred on-demand dependencies (packaged into archives without forcing boot residency).
    pub(super) deferred_dependencies: Vec<AssetProductRef>,
}

impl Payload {
    pub(super) fn all_dependencies(&self) -> impl Iterator<Item = AssetProductRef> + '_ {
        self.dependencies
            .iter()
            .chain(&self.deferred_dependencies)
            .copied()
    }
}

pub(super) struct Pack {
    pub(super) products: BTreeMap<AssetProductRef, Payload>,
    pub(super) paths: BTreeMap<AssetId, AssetSourcePath>,
    pub(super) pso_manifest: Option<Vec<u8>>,
    pub(super) pso_manifest_cooked: Option<Vec<u8>>,
}

impl Pack {
    pub(super) fn len(&self) -> usize {
        self.products.len()
    }

    pub(super) fn pso_files(&self) -> impl Iterator<Item = (&'static str, &[u8])> {
        [
            (PSO_MANIFEST, self.pso_manifest.as_deref()),
            (PSO_MANIFEST_COOKED, self.pso_manifest_cooked.as_deref()),
        ]
        .into_iter()
        .filter_map(|(name, bytes)| Some((name, bytes?)))
    }

    pub(super) fn write(
        &self,
        output: &mut (impl Seek + Write),
        entry_scene: Option<AssetProductRef>,
        boot: &[AssetProductRef],
    ) -> Result<(), NpakError> {
        use nara_scene::cooked::boot::{
            MAX_BOOT_PRODUCT_BYTES, boot_index_entry, encode_boot_index, uses_boot_index_id,
        };

        if self.products.keys().copied().any(uses_boot_index_id) {
            return Err(NpakError::InvalidHeader(
                "ordinary assets may not use the reserved scene boot index UUID",
            ));
        }
        let boot_bytes: u64 = boot
            .iter()
            .map(|key| self.products[key].bytes.len() as u64)
            .sum();
        if boot_bytes > MAX_BOOT_PRODUCT_BYTES {
            return Err(NpakError::InvalidHeader(
                "scene boot products exceed the residency budget",
            ));
        }
        let index = encode_boot_index(entry_scene, boot)?;
        let mut entries = self
            .products
            .iter()
            .map(|(&reference, payload)| {
                NpakInput::for_product(reference, payload.kind, &payload.bytes, payload.compression)
            })
            .collect::<Vec<_>>();
        if entry_scene.is_some() || !boot.is_empty() {
            entries.push(boot_index_entry(&index));
        }
        let paths = self
            .paths
            .iter()
            .map(|(&id, path)| (path, id))
            .collect::<Vec<_>>();
        write_npak_with_paths(output, &entries, &paths)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::process::ProjectTrust;

    fn check_budget(bytes: usize, entries: usize, expected: &str) {
        let project = tempfile::tempdir().unwrap();
        let assets = project.path().join("assets");
        fs::create_dir(&assets).unwrap();
        let ids = [
            "0193f300-657f-7000-8000-000000000101".parse().unwrap(),
            "0193f300-657f-7000-8000-000000000102".parse().unwrap(),
        ];
        for (index, id) in ids.iter().enumerate() {
            fs::write(assets.join(format!("{index}.bin")), b"raw").unwrap();
            fs::write(
                assets.join(format!("{index}.bin.meta")),
                format!("AssetMeta(id: \"{id}\", importer: \"nara.raw\", settings: ())"),
            )
            .unwrap();
        }
        let mut cooker = Cooker::open(
            project.path(),
            &ProjectPaths::default(),
            ExportTarget::Host,
            ProjectTrust::Untrusted.into(),
            ComponentSchemaCatalog::default(),
            importers::registry().unwrap(),
        )
        .unwrap();
        assert_eq!(
            cooker
                .build_pack_with_budget(
                    &[],
                    &ids,
                    None,
                    &mut || false,
                    PackBudget {
                        bytes: 6,
                        entries: 2
                    }
                )
                .unwrap()
                .len(),
            2
        );
        match cooker.build_pack_with_budget(
            &[],
            &ids,
            None,
            &mut || false,
            PackBudget { bytes, entries },
        ) {
            Err(DeliveryError::Asset { id, path, message }) => {
                assert_eq!(id, ids[1]);
                assert_eq!(path, "assets/1.bin");
                assert!(message.contains(expected), "{message}");
            }
            _ => panic!("expected a structured budget failure for the second asset"),
        }
    }

    #[test]
    fn cook_enforces_cumulative_payload_bytes() {
        check_budget(5, 2, "payload byte budget");
    }

    #[test]
    fn cook_enforces_cumulative_entry_count() {
        check_budget(6, 1, "entry budget");
    }
}
