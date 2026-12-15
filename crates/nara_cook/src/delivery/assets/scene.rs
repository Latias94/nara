use std::collections::BTreeMap;

use nara_asset::{
    AssetProductRef, AssetReferenceDemand, PREFAB_IMPORTER, cook::ImportCacheOptions,
    cooked::NpakEntryKind,
};
use nara_audio::AudioStreamPlayer;
use nara_core::AssetId;
use nara_render_data::{
    FoliageField3dSource, IrradianceProbe3d, LightCookie3d, LightmapAtlas3d, LodGroup3d,
    Mesh2dSource, MultiMesh2d, MultiMesh3d, ParticleEmitter2d, Terrain3dSource, WorldUi3d,
    WorldUiSource,
};
use nara_scene::{
    MAX_SOURCE_DOCUMENT_BYTES,
    authoring::{
        SceneDocument, TilemapSource,
        prefab::{expand_prefabs, expand_prefabs_for_editor},
    },
    components::{Mesh3d, ModelScene3dSource, SpriteAnimatorSource, StandardMaterial},
    cook::{PrefabCook, cook_flattened_scene},
    cooked::{CookedRegistry, PreparedScene},
};

use super::{
    Cooker, DeliveryError,
    links::{AudioStreamReference, ProductLinks, SpriteAnimationReference, TilemapReference},
    source::Source,
};
use crate::{delivery::freshness::CookInputs, preview::document_links};

impl Cooker {
    pub(super) fn cook_scene(
        &self,
        asset: Source<'_>,
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(Vec<u8>, bool), DeliveryError> {
        let source = self.read(asset, MAX_SOURCE_DOCUMENT_BYTES, inputs.as_deref_mut())?;
        let scene = self.parse_document(asset, &source)?;
        let mut prefab_inputs = BTreeMap::new();
        let load = |id| self.read_prefab(id, &mut prefab_inputs, inputs.as_deref_mut());
        let inspection = self.inspection_unknowns.is_some();
        let mut expanded = if inspection {
            expand_prefabs_for_editor(&scene, &self.catalog, load)
        } else {
            expand_prefabs(&scene, &self.catalog, load)
        }
        .map_err(|error| asset.prefab_error(error))?;
        if inspection {
            for entity in &mut expanded.document.entities {
                entity
                    .components
                    .retain(|_, component| component.value().is_some());
            }
        }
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

    pub(super) fn cook_prefab(
        &self,
        asset: Source<'_>,
        mut inputs: Option<&mut CookInputs>,
        options: &mut ImportCacheOptions<'_>,
    ) -> Result<(Vec<u8>, bool), DeliveryError> {
        let source = self.read(asset, MAX_SOURCE_DOCUMENT_BYTES, inputs.as_deref_mut())?;
        let prefab = self.parse_document(asset, &source)?;
        let mut prefab_inputs = BTreeMap::new();
        let load = |id| self.read_prefab(id, &mut prefab_inputs, inputs.as_deref_mut());
        let prepared = if self.inspection_unknowns.is_some() {
            PrefabCook::prepare_for_inspection(asset.id, &prefab, &self.catalog, load)
        } else {
            PrefabCook::prepare(asset.id, &prefab, &self.catalog, load)
        }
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
        let source = self.read(prefab, MAX_SOURCE_DOCUMENT_BYTES, cook_inputs)?;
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

pub(super) fn link_registry(asset: Source<'_>) -> Result<CookedRegistry, DeliveryError> {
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

pub(super) fn record_component_links(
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
                    layer.albedo_texture.as_ref(),
                    layer.normal_texture.as_ref(),
                    layer.ao_roughness_height_texture.as_ref(),
                ]
                .into_iter()
                .flatten()
                .filter_map(nara_asset::AssetSlot::product_ref)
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
            let multi_material = multi
                .material
                .as_ref()
                .and_then(nara_asset::AssetSlot::product_ref);
            for mesh in std::iter::once(&multi.mesh)
                .chain(multi.lods.iter().map(|lod| &lod.mesh))
                .filter_map(nara_asset::AssetSlot::product_ref)
            {
                links
                    .product_kinds
                    .push((owner, mesh, NpakEntryKind::Mesh, true));
                links.record_draw(owner, mesh, multi_material.or(material));
            }
            if let Some(material) = multi_material {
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
