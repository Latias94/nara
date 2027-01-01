use std::collections::BTreeMap;

use nara_asset::cook::hash;
use nara_asset::{
    AssetProductRef, AssetReferenceDemand, PREFAB_IMPORTER, cook::ImportCacheOptions,
    cooked::NpakEntryKind,
};
use nara_audio::AudioStreamPlayer;
use nara_core::AssetId;
#[cfg(feature = "schema-3d")]
use nara_render_data_3d::{DetailLayer3d, LodGroup3d, MultiMesh3d};
use nara_scene::{
    MAX_SOURCE_DOCUMENT_BYTES,
    authoring::{
        SceneDocument, TilemapSource,
        prefab::{
            ExpandOptions, PrefabResolverCache, expand_prefabs_for_editor_with_cache,
            expand_prefabs_with_cache,
        },
    },
    components::{
        Mesh3d, ModelScene3dSource, SpriteAnimatorSource, StandardMaterial, TileOrientations,
        TilemapTerrainIntent,
    },
    cook::{PrefabCook, cook_flattened_scene},
    cooked::{CookedRegistry, PreparedScene},
};

use super::{
    Cooker, DeliveryError,
    links::{AudioStreamReference, ProductLinks, SpriteAnimationReference, TilemapReference},
    source::Source,
};
use crate::{delivery::freshness::CookInputs, preview::document_links};

pub(super) struct ExpandedScene {
    pub source: Vec<u8>,
    pub document: SceneDocument,
    pub version: String,
}

impl Cooker {
    pub(super) fn expand_scene(
        &self,
        asset: Source<'_>,
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<ExpandedScene, DeliveryError> {
        let source = self.read(asset, MAX_SOURCE_DOCUMENT_BYTES, inputs.as_deref_mut())?;
        let scene = self.parse_document(asset, &source)?;
        let mut prefab_inputs = BTreeMap::new();
        let mut interrupted = false;
        let mut resolver_cache = PrefabResolverCache::new();
        let mut transitive_deps = Vec::new();
        let load = |id| {
            if (options.stop)() {
                interrupted = true;
                return Err(DeliveryError::Interrupted);
            }
            self.read_prefab(id, &mut prefab_inputs, inputs.as_deref_mut())
        };
        let on_dep = |dep| transitive_deps.push(dep);
        let inspection = self.inspection_unknowns.is_some();
        let mut expanded = if inspection {
            expand_prefabs_for_editor_with_cache(
                &scene,
                &self.catalog,
                ExpandOptions::default(),
                &mut resolver_cache,
                load,
                on_dep,
            )
        } else {
            expand_prefabs_with_cache(
                &scene,
                &self.catalog,
                ExpandOptions::default(),
                &mut resolver_cache,
                load,
                on_dep,
            )
        }
        .map_err(|error| {
            if interrupted {
                DeliveryError::Interrupted
            } else {
                asset.prefab_error(error)
            }
        })?;
        // Ensure every transitive prefab dependency (even on cache hits) contributes to NIC1
        // cache version hashing and CookInputs freshness tracking.
        for dep in transitive_deps
            .into_iter()
            .chain(expanded.prefab_dependencies.iter().copied())
        {
            if !prefab_inputs.contains_key(&dep) {
                self.read_prefab(dep, &mut prefab_inputs, inputs.as_deref_mut())?;
            }
        }
        if inspection {
            for entity in &mut expanded.document.entities {
                crate::delivery::check_stop(options.stop)?;
                entity
                    .components
                    .retain(|_, component| component.value().is_some());
            }
        }
        let version = self.document_cache_version("nara.scene.nscn.v1", prefab_inputs);
        Ok(ExpandedScene {
            source,
            document: expanded.document,
            version,
        })
    }

    pub(super) fn cook_scene(
        &self,
        asset: Source<'_>,
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(Vec<u8>, bool), DeliveryError> {
        let ExpandedScene {
            source,
            document,
            version,
        } = self.expand_scene(asset, inputs.as_deref_mut(), options)?;
        #[cfg(feature = "schema-3d")]
        let (version, biome) = if self.inspection_unknowns.is_some() {
            (version, None)
        } else {
            let mut version = version;
            let biome = self.biome_inputs(asset, &document, &mut version, inputs, options)?;
            (version, biome)
        };
        self.cached(
            asset,
            &source,
            &version,
            NpakEntryKind::Scene,
            options,
            || {
                #[cfg(feature = "schema-3d")]
                let document = if let Some(biome) = biome {
                    biome.expand(asset, document)?
                } else {
                    document
                };
                cook_flattened_scene(&document, &self.catalog)
                    .map(|scene| scene.bytes)
                    .map_err(|error| asset.cook_error(error))
            },
        )
    }

    pub(super) fn cook_prefab(
        &self,
        asset: Source<'_>,
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(Vec<u8>, bool), DeliveryError> {
        let source = self.read(asset, MAX_SOURCE_DOCUMENT_BYTES, inputs.as_deref_mut())?;
        let prefab = self.parse_document(asset, &source)?;
        let mut prefab_inputs = BTreeMap::new();
        let mut interrupted = false;
        let load = |id| {
            if (options.stop)() {
                interrupted = true;
                return Err(DeliveryError::Interrupted);
            }
            self.read_prefab(id, &mut prefab_inputs, inputs.as_deref_mut())
        };
        let prepared = if self.inspection_unknowns.is_some() {
            PrefabCook::prepare_for_inspection(asset.id, &prefab, &self.catalog, load)
        } else {
            let mut resolver_cache = PrefabResolverCache::new();
            PrefabCook::prepare_with_cache(
                asset.id,
                &prefab,
                &self.catalog,
                &mut resolver_cache,
                load,
            )
        }
        .map_err(|error| {
            if interrupted {
                DeliveryError::Interrupted
            } else {
                asset.cook_error(error)
            }
        })?;
        for &dep in prepared.prefab_dependencies() {
            if !prefab_inputs.contains_key(&dep) {
                self.read_prefab(dep, &mut prefab_inputs, inputs.as_deref_mut())?;
            }
        }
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
        inputs: &mut BTreeMap<AssetId, hash::Hash>,
        cook_inputs: Option<&mut CookInputs>,
    ) -> Result<SceneDocument, DeliveryError> {
        let prefab = self.require_importer(id, PREFAB_IMPORTER)?;
        let source = self.read(prefab, MAX_SOURCE_DOCUMENT_BYTES, cook_inputs)?;
        let mut fingerprint = hash::Hasher::new();
        fingerprint.update(hash::hash_bytes(&source).as_bytes());
        fingerprint.update(hash::hash_bytes(prefab.meta.as_ron().as_bytes()).as_bytes());
        inputs.insert(id, fingerprint.finalize());
        self.parse_document(prefab, &source)
    }

    fn document_cache_version(
        &self,
        version: &str,
        prefab_inputs: BTreeMap<AssetId, hash::Hash>,
    ) -> String {
        let mut fingerprint = hash::Hasher::new();
        fingerprint.update(document_links::LINK_VERSION.as_bytes());
        fingerprint.update(self.catalog_fingerprint.as_bytes());
        for (id, hash) in prefab_inputs {
            fingerprint.update(id.as_uuid().as_bytes());
            fingerprint.update(hash.as_bytes());
        }
        format!("{version}.{}", fingerprint.finalize().to_hex())
    }
    fn parse_document(
        &self,
        asset: Source<'_>,
        bytes: &[u8],
    ) -> Result<SceneDocument, DeliveryError> {
        let document = SceneDocument::parse_with(asset.utf8(bytes)?, self.catalog.components())
            .map_err(|error| asset.error(error))?;
        // Read-only inspection can follow known links while an author's project schema is
        // unavailable. Actual delivery still requires a codec for every component.
        if let Some(unknowns) = &self.inspection_unknowns {
            let mut unknowns = unknowns.borrow_mut();
            for entity in &document.entities {
                for (id, component) in &entity.components {
                    if component.value().is_none() {
                        unknowns.entry(asset.id).or_default().insert(id.clone());
                    }
                }
            }
        }
        Ok(document)
    }
}

pub(super) fn link_registry(asset: Source<'_>) -> Result<&'static CookedRegistry, DeliveryError> {
    document_links::registry().map_err(|error| asset.error(error))
}

pub(super) fn record_component_links(
    asset: Source<'_>,
    owner: AssetProductRef,
    prepared: &PreparedScene<'_>,
    links: &mut ProductLinks,
    stop: &mut dyn FnMut() -> bool,
) -> Result<(), DeliveryError> {
    for row in prepared.rows() {
        crate::delivery::check_stop(stop)?;
        #[cfg(any(feature = "schema-2d", feature = "schema-3d"))]
        if row.get::<nara_render_data::AtmosphereSettings>().is_some()
            && row.get::<nara_camera_rig::AtmosphereVolume>().is_none()
        {
            return Err(asset.error(format!(
                "entity {} has AtmosphereSettings without AtmosphereVolume on the same entity",
                row.id()
            )));
        }
        document_links::visit_rgba8_links(&row, |image| links.require_rgba8(image));
        document_links::visit_component_links(&row, |reference, kind, demand| {
            links.product_kinds.push((
                owner,
                reference,
                kind,
                demand == AssetReferenceDemand::Immediate,
            ));
        });
        #[cfg(feature = "schema-3d")]
        let detail_uv = row
            .get::<DetailLayer3d>()
            .and_then(DetailLayer3d::required_uv_set)
            .map(|set| (row.id(), set));
        #[cfg(not(feature = "schema-3d"))]
        let detail_uv = None;
        let material = row
            .get::<StandardMaterial>()
            .and_then(|source| source.0.product_ref());
        if let Some(mesh) = row.get::<Mesh3d>().and_then(|mesh| mesh.0.product_ref()) {
            links.record_draw(owner, mesh, material, detail_uv);
        }
        #[cfg(feature = "schema-3d")]
        if let Some(multi) = row.get::<MultiMesh3d>() {
            let multi_material = multi
                .material
                .as_ref()
                .and_then(nara_asset::AssetSlot::product_ref);
            if let Some(mesh) = multi.mesh.product_ref() {
                links.record_draw(owner, mesh, multi_material.or(material), detail_uv);
            }
            for lod in &multi.lods {
                if let Some(mesh) = lod.mesh.product_ref() {
                    let lod_material = lod
                        .material
                        .as_ref()
                        .and_then(nara_asset::AssetSlot::product_ref);
                    links.record_draw(
                        owner,
                        mesh,
                        lod_material.or(multi_material).or(material),
                        detail_uv,
                    );
                }
            }
            // Shadow coverage uses the base material only.
            if let Some(proxy) = multi
                .shadow_proxy
                .as_ref()
                .and_then(nara_asset::AssetSlot::product_ref)
            {
                links.record_draw(owner, proxy, multi_material.or(material), None);
            }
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
            links.audio_streams.push(AudioStreamReference {
                owner,
                entity: row.id(),
                field: "clip",
                clip,
            });
        }
        #[cfg(feature = "schema-3d")]
        if let Some(lod) = row.get::<LodGroup3d>() {
            for level in &lod.levels {
                let override_material = level
                    .material
                    .as_ref()
                    .and_then(nara_asset::AssetSlot::product_ref);
                if let Some(mesh) = level.mesh.product_ref() {
                    links.record_draw(owner, mesh, override_material.or(material), detail_uv);
                }
            }
        }
        if let Some(map) = row.get::<TilemapSource>() {
            map.validate().map_err(|error| {
                asset.error(format!(
                    "invalid tilemap on {} in product {owner}: {error}",
                    row.id()
                ))
            })?;
            if let Some(orientations) = row.get::<TileOrientations>() {
                orientations.validate_for(map).map_err(|error| {
                    asset.error(format!(
                        "invalid tile orientations on {} in product {owner}: {error}",
                        row.id()
                    ))
                })?;
            }
            let intent = row.get::<TilemapTerrainIntent>();
            if let Some(intent) = intent {
                intent.validate_for(map).map_err(|error| {
                    asset.error(format!(
                        "invalid tilemap terrain intent on {} in product {owner}: {error}",
                        row.id()
                    ))
                })?;
            }
            links.tilemaps.push(TilemapReference {
                owner,
                entity: row.id(),
                tileset: map.tileset,
                largest_cell: map.cells.0.iter().copied().max().unwrap_or(0),
                terrain: intent.map(|intent| (map.clone(), intent.clone())),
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
        if let Some(sprite) = row.get::<nara_scene::components::Sprite3dSource>()
            && let Some(set) = sprite.flipbook
            && let Some(clip) = sprite.resolved_flipbook_clip()
        {
            links
                .sprite_animations
                .entry(set)
                .or_default()
                .push(SpriteAnimationReference {
                    owner,
                    entity: row.id(),
                    clip: clip.to_owned(),
                });
        }
    }
    Ok(())
}
