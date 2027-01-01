use std::collections::{BTreeMap, BTreeSet};

use nara_asset::{
    AssetProductRef, AssetSourcePath, ResolveProduct, ResolveProductError,
    convex_hull::convex_collision_kind,
    cooked::NpakEntryKind,
    fret::FretAtlasPage,
    image::{ImageColorSpace, ImageExtent, ImageFormat},
    model::{CharacterRigAsset, MeshAsset, MeshTopology, ModelAsset, SkeletonAsset},
    tilemap::TileSetAsset,
};
use nara_audio::{AudioCodec, MusicSourceMode};
use nara_core::{AssetId, EntityUuid};
use nara_scene::components::{TilemapSource, TilemapTerrainIntent};
use nara_sprite_anim::{SpriteAnimationSet, validate_sprite_animation_clip};

#[cfg(feature = "3d")]
use super::pso;
use super::{
    Cooker, DeliveryError,
    pack::{MAX_PACK_DEPENDENCY_EDGES, MAX_PRODUCT_DEPENDENCIES, Pack, Payload},
    source::Source,
};
use crate::delivery::{
    check_stop,
    product_validation::{LinkPolicy, References},
};

pub(super) struct TilemapReference {
    pub(super) owner: AssetProductRef,
    pub(super) entity: EntityUuid,
    pub(super) tileset: AssetProductRef,
    pub(super) largest_cell: u16,
    pub(super) terrain: Option<(TilemapSource, TilemapTerrainIntent)>,
}

pub(super) struct SpriteAnimationReference {
    pub(super) owner: AssetProductRef,
    pub(super) entity: EntityUuid,
    pub(super) clip: String,
}

pub(super) struct AudioStreamReference {
    pub(super) owner: AssetProductRef,
    pub(super) entity: EntityUuid,
    pub(super) field: &'static str,
    pub(super) clip: AssetId,
}

#[derive(Clone, Copy)]
pub(super) enum TileSurfaceMapRole {
    Normal,
    SpecularRoughness,
    Mask,
}

impl TileSurfaceMapRole {
    fn label(self) -> &'static str {
        match self {
            Self::Normal => "normal_map",
            Self::SpecularRoughness => "specular_roughness_map",
            Self::Mask => "mask_map",
        }
    }
}

pub(super) struct TileSurfaceMapCheck {
    pub(super) owner: AssetProductRef,
    pub(super) albedo: AssetProductRef,
    pub(super) map: AssetProductRef,
    pub(super) role: TileSurfaceMapRole,
}

#[derive(Default)]
pub(super) struct ProductLinks {
    pub(super) policy: crate::delivery::DeliveryPolicy,
    // Set union gives exact-pixel consumers precedence over ordinary sampled uses.
    pub(super) textures: BTreeMap<AssetId, nara_asset::image::TextureConstraints>,
    pub(super) texture_warnings: Vec<crate::diagnostics::Diagnostic>,
    #[cfg(feature = "3d")]
    pub(super) pso: pso::PsoProducts,
    pub(super) meshes: BTreeMap<AssetProductRef, MeshTopology>,
    pub(super) models:
        BTreeMap<AssetProductRef, BTreeSet<(AssetProductRef, Option<AssetProductRef>)>>,
    pub(super) tilemaps: Vec<TilemapReference>,
    pub(super) tilesets: BTreeMap<AssetProductRef, TileSetAsset>,
    pub(super) sprite_animations: BTreeMap<AssetId, Vec<SpriteAnimationReference>>,
    pub(super) audio_streams: Vec<AudioStreamReference>,
    pub(super) video_audio: Vec<(AssetProductRef, AssetProductRef)>,
    pub(super) mix_audio: BTreeSet<(AssetProductRef, AssetProductRef, MusicSourceMode)>,
    pub(super) audio_products: BTreeMap<AssetProductRef, (AudioCodec, bool)>,
    pub(super) product_kinds: Vec<(AssetProductRef, AssetProductRef, NpakEntryKind, bool)>,
    pub(super) image_extents: BTreeMap<AssetProductRef, ImageExtent>,
    pub(super) image_meta: BTreeMap<AssetProductRef, (ImageFormat, ImageColorSpace)>,
    pub(super) tile_surface_maps: Vec<TileSurfaceMapCheck>,
    #[cfg(feature = "2d")]
    pub(super) tile_atlases: Vec<(AssetProductRef, AssetProductRef, ImageExtent)>,
    pub(super) fret_atlas_pages: Vec<(AssetProductRef, usize, FretAtlasPage)>,
    pub(super) skins: BTreeMap<(AssetProductRef, AssetProductRef, usize), AssetProductRef>,
    pub(super) morphs: BTreeMap<(AssetProductRef, usize), (AssetProductRef, EntityUuid)>,
    pub(super) mesh_morph_counts: BTreeMap<AssetProductRef, usize>,
    pub(super) mesh_materials: BTreeMap<(AssetProductRef, AssetProductRef), AssetProductRef>,
    pub(super) model_material_overrides:
        BTreeMap<(AssetProductRef, AssetProductRef), AssetProductRef>,
    pub(super) model_colliders: BTreeMap<AssetProductRef, BTreeSet<AssetProductRef>>,
    pub(super) optional_model_lods:
        Vec<(AssetProductRef, AssetProductRef, Option<AssetProductRef>)>,
    pub(super) character_rigs: Vec<(AssetProductRef, AssetProductRef)>,
    #[cfg(feature = "3d")]
    pub(super) pose_databases: Vec<(AssetProductRef, nara_animation::PoseDatabaseAsset)>,
    detail_uv_sets: Vec<(AssetProductRef, EntityUuid, AssetProductRef, usize)>,
    pub(super) mesh_uv_sets: BTreeMap<AssetProductRef, [bool; 2]>,
    pub(super) material_uv_sets: BTreeMap<AssetProductRef, [bool; 2]>,
}

// Bound the owner × hull expansion before allocating a graph that cannot be shipped.
// An owner may reference the same hull through multiple models.
fn reserve_hull(
    targets: &mut BTreeSet<AssetProductRef>,
    hull: AssetProductRef,
    remaining: &mut usize,
) -> Result<(), &'static str> {
    if targets.contains(&hull) {
        return Ok(());
    }
    if targets.len() >= MAX_PRODUCT_DEPENDENCIES {
        return Err("convex hull links exceed the per-product limit");
    }
    *remaining = remaining
        .checked_sub(1)
        .ok_or("cooked pack dependency edge budget exceeded")?;
    targets.insert(hull);
    Ok(())
}

impl ProductLinks {
    pub(super) fn require_rgba8(&mut self, product: AssetProductRef) {
        self.textures
            .entry(product.source_id())
            .or_default()
            .rgba8
            .insert(product);
    }

    pub(super) fn require_mask(&mut self, image: AssetProductRef, alpha: f32, cutoff: f32) {
        let constraints = self.textures.entry(image.source_id()).or_default();
        constraints.masks.insert(image);
        if image.is_primary() {
            if let Some(code) = (0..=u8::MAX).find(|&a| f32::from(a) / 255.0 * alpha >= cutoff) {
                constraints.alpha_cutoffs.insert(code);
            } else {
                constraints.unpassable_mask = true;
            }
        }
    }

    /// Merge wire links into the declared dependency list without reordering positional edges.
    pub(super) fn record_references(
        &mut self,
        asset: Source<'_>,
        owner: AssetProductRef,
        policy: LinkPolicy,
        refs: References,
        required: &mut Vec<AssetProductRef>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<AssetProductRef>, DeliveryError> {
        self.optional_model_lods.extend(
            refs.optional_lods
                .into_iter()
                .map(|(mesh, material)| (owner, mesh, material)),
        );
        required.extend(refs.required);
        let mut deferred = refs.deferred;
        for (target, expected) in refs.deferred_typed {
            check_stop(stop)?;
            self.product_kinds.push((owner, target, expected, false));
            if policy == LinkPolicy::Video {
                self.video_audio.push((owner, target));
            }
            deferred.push(target);
        }
        if matches!(policy, LinkPolicy::Video | LinkPolicy::Deferred) {
            let mut weak = BTreeSet::new();
            for &target in &deferred {
                check_stop(stop)?;
                if target == owner {
                    return Err(asset.error(format!("product {owner} links to itself")));
                }
                weak.insert(target);
            }
            required.retain(|id| !weak.contains(id));
        }
        for (target, expected) in refs.required_typed {
            check_stop(stop)?;
            if target == owner {
                return Err(asset.error(format!("product {owner} links to itself")));
            }
            // The mix validator has already partitioned its declared resident and streaming clips.
            if policy != LinkPolicy::AudioMix {
                required.push(target);
            }
            self.product_kinds.push((owner, target, expected, true));
        }
        Ok(deferred)
    }

    pub(super) fn record_draw(
        &mut self,
        owner: AssetProductRef,
        mesh: AssetProductRef,
        material: Option<AssetProductRef>,
        detail_uv: Option<(EntityUuid, usize)>,
    ) {
        if let Some((entity, set)) = detail_uv {
            self.detail_uv_sets.push((owner, entity, mesh, set));
        }
        #[cfg(feature = "3d")]
        self.pso.draws.insert((mesh, material));
        if let Some(material) = material {
            self.mesh_materials.entry((mesh, material)).or_insert(owner);
        }
    }

    pub(super) fn require_primary(
        &mut self,
        owner: AssetProductRef,
        target: AssetId,
        kind: NpakEntryKind,
    ) {
        self.product_kinds
            .push((owner, AssetProductRef::primary(target), kind, true));
    }
}

impl ProductLinks {
    pub(super) fn check_inspected_kinds(
        &self,
        inspected: &BTreeMap<AssetProductRef, NpakEntryKind>,
        stop: &mut dyn FnMut() -> bool,
        mut report: impl FnMut(DeliveryError, AssetProductRef),
    ) -> Result<(), DeliveryError> {
        for &(owner, reference, expected, _) in &self.product_kinds {
            check_stop(stop)?;
            // Missing products already carry a diagnostic from the dependency walk.
            if let Some(&actual) = inspected.get(&reference)
                && actual != expected
            {
                report(
                    DeliveryError::WrongProductKind {
                        owner,
                        reference,
                        expected,
                        actual,
                    },
                    reference,
                );
            }
        }
        for &(owner, reference, _) in &self.optional_model_lods {
            check_stop(stop)?;
            if let Some(&actual) = inspected.get(&reference)
                && actual != NpakEntryKind::Mesh
            {
                report(
                    DeliveryError::WrongProductKind {
                        owner,
                        reference,
                        expected: NpakEntryKind::Mesh,
                        actual,
                    },
                    reference,
                );
            }
        }
        Ok(())
    }

    pub(super) fn check_mix_audio(
        &self,
        cooker: &Cooker,
        stop: &mut dyn FnMut() -> bool,
        mut report: impl FnMut(DeliveryError, AssetProductRef),
    ) -> Result<(), DeliveryError> {
        for &(owner, dependency) in &self.video_audio {
            check_stop(stop)?;
            if let Some((codec, _)) = self.audio_products.get(&dependency)
                && *codec != AudioCodec::Opus
            {
                report(
                    cooker.asset(owner.source_id())?.error(format!(
                        "video {owner} requires an Ogg Opus companion, got {codec:?}"
                    )),
                    dependency,
                );
            }
        }
        for &(owner, dependency, mode) in &self.mix_audio {
            check_stop(stop)?;
            let Some(&(codec, fits)) = self.audio_products.get(&dependency) else {
                continue;
            };
            let message = match mode {
                MusicSourceMode::Streaming
                    if !matches!(codec, AudioCodec::OggVorbis | AudioCodec::Opus) =>
                {
                    format!(
                        "music stream {dependency} in {owner} requires Ogg Vorbis or Opus audio, got {codec:?}"
                    )
                }
                MusicSourceMode::Resident if !fits => format!(
                    "product {owner} requires audio {dependency} as an immediate static clip, exceeding the static PCM limit"
                ),
                _ => continue,
            };
            report(cooker.asset(owner.source_id())?.error(message), dependency);
        }
        Ok(())
    }
    pub(super) fn finish(
        mut self,
        cooker: &mut Cooker,
        mut pack: BTreeMap<AssetProductRef, Payload>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Pack, DeliveryError> {
        let mut first = None;
        self.check_mix_audio(cooker, stop, |error, _| {
            first.get_or_insert(error);
        })?;
        if let Some(error) = first {
            return Err(error);
        }
        // Every derived hull belongs to the same source bundle as its model node's linked mesh.
        // Traversal has imported those bundles. Attach the hulls to the scene or prefab that
        // requests collision so its segment closure includes them.
        let mut hull_links = BTreeMap::<_, BTreeSet<_>>::new();
        let mut remaining = MAX_PACK_DEPENDENCY_EDGES;
        for (model, owners) in self.model_colliders {
            check_stop(stop)?;
            let Some(payload) = pack
                .get(&model)
                .filter(|payload| payload.kind == NpakEntryKind::Model)
            else {
                continue; // The model link already has a kind check below.
            };
            let asset = cooker.asset(model.source_id())?;
            let model =
                ModelAsset::from_cooked(&payload.bytes).map_err(|error| asset.error(error))?;
            let hulls: BTreeSet<_> = model
                .nodes()
                .iter()
                .filter(|node| {
                    node.primitives.iter().any(|primitive| {
                        self.meshes.get(&primitive.mesh) == Some(&MeshTopology::TriangleList)
                    })
                })
                .filter_map(|node| node.convex_hull_product())
                .collect();
            if hulls.is_empty() {
                return Err(asset.error("convex hull collision requires a triangle mesh"));
            }
            for owner in owners {
                let targets = hull_links.entry(owner).or_default();
                for &hull in &hulls {
                    check_stop(stop)?;
                    reserve_hull(targets, hull, &mut remaining)
                        .map_err(|reason| asset.error(format!("{reason} at product {owner}")))?;
                }
            }
        }
        let hull_kind = convex_collision_kind();
        let hull_links = hull_links.into_iter().flat_map(|(owner, hulls)| {
            hulls
                .into_iter()
                .map(move |hull| (owner, hull, hull_kind, true))
        });
        for (owner, reference, expected, immediate) in
            self.product_kinds.into_iter().chain(hull_links)
        {
            check_stop(stop)?;
            PackedProducts(&pack)
                .resolve_product(reference, expected)
                .map_err(|error| match error {
                    ResolveProductError::Missing(_) => {
                        cooker.missing_product(reference, Some(owner))
                    }
                    ResolveProductError::WrongKind { actual, .. } => {
                        DeliveryError::WrongProductKind {
                            owner,
                            reference,
                            expected,
                            actual,
                        }
                    }
                })?;
            if immediate
                && owner != reference
                && let Some(payload) = pack.get_mut(&owner)
                && !payload.dependencies.contains(&reference)
            {
                payload.dependencies.push(reference);
            }
        }
        for (model_ref, lod_mesh, material) in self.optional_model_lods {
            check_stop(stop)?;
            let Some(payload) = pack.get(&lod_mesh) else {
                continue;
            };
            if payload.kind != NpakEntryKind::Mesh {
                return Err(DeliveryError::WrongProductKind {
                    owner: model_ref,
                    reference: lod_mesh,
                    expected: NpakEntryKind::Mesh,
                    actual: payload.kind,
                });
            }
            self.models
                .entry(model_ref)
                .or_default()
                .insert((lod_mesh, material));
            if let Some(material) = material {
                self.mesh_materials
                    .entry((lod_mesh, material))
                    .or_insert(model_ref);
            }
        }
        for (model_ref, rig_ref) in self.character_rigs {
            check_stop(stop)?;
            let asset = cooker.asset(model_ref.source_id())?;
            let model_payload = pack
                .get(&model_ref)
                .ok_or_else(|| cooker.missing_product(model_ref, None))?;
            let rig_payload = pack
                .get(&rig_ref)
                .ok_or_else(|| cooker.missing_product(rig_ref, Some(model_ref)))?;
            let model = ModelAsset::from_cooked(&model_payload.bytes)
                .map_err(|error| asset.error(error))?;
            let rig = CharacterRigAsset::from_cooked(&rig_payload.bytes)
                .map_err(|error| asset.error(error))?;
            rig.validate_against_model(&model).map_err(|error| {
                asset.error(format!(
                    "character rig {rig_ref} does not match model {model_ref}: {error}"
                ))
            })?;
        }
        #[cfg(feature = "3d")]
        for (db_ref, db) in self.pose_databases {
            check_stop(stop)?;
            let asset = cooker.asset(db_ref.source_id())?;
            for (clip_id, &hot_ref) in db.hot_clips().iter().enumerate() {
                check_stop(stop)?;
                let hot_payload = pack
                    .get(&hot_ref)
                    .ok_or_else(|| cooker.missing_product(hot_ref, Some(db_ref)))?;
                let hot_clip =
                    nara_animation::SkeletalClipAsset::from_bytes(hot_payload.bytes.clone())
                        .map_err(|error| {
                            asset.error(format!(
                                "pose database {db_ref} hot clip {clip_id} ({hot_ref}) failed validation: {error}"
                            ))
                        })?;
                db.validate_hot_clip(clip_id as u32, &hot_clip)
                    .map_err(|_| {
                        asset.error(format!(
                            "pose database {db_ref} clip {clip_id} hot clip {hot_ref} does not match PDB0 header"
                        ))
                    })?;
            }
        }
        for ((model, material), owner) in self.model_material_overrides {
            check_stop(stop)?;
            #[cfg(feature = "3d")]
            self.pso.model_overrides.insert((model, material));
            if let Some(primitives) = self.models.get(&model) {
                for &(mesh, _) in primitives {
                    self.mesh_materials.entry((mesh, material)).or_insert(owner);
                }
            }
        }
        for (owner, entity, mesh, set) in self.detail_uv_sets {
            check_stop(stop)?;
            let provided = self
                .mesh_uv_sets
                .get(&mesh)
                .ok_or_else(|| cooker.missing_product(mesh, Some(owner)))?;
            if !provided[set] {
                return Err(cooker.asset(owner.source_id())?.error(format!(
                    "product {owner} mesh {mesh} lacks UV set {set} required by DetailLayer3d on {entity}"
                )));
            }
        }
        for ((mesh, material), owner) in self.mesh_materials {
            check_stop(stop)?;
            let provided = self
                .mesh_uv_sets
                .get(&mesh)
                .ok_or_else(|| cooker.missing_product(mesh, Some(owner)))?;
            let required = self
                .material_uv_sets
                .get(&material)
                .ok_or_else(|| cooker.missing_product(material, Some(owner)))?;
            for (set, (&provided, &required)) in provided.iter().zip(required).enumerate() {
                if required && !provided {
                    return Err(cooker.asset(owner.source_id())?.error(format!(
                        "product {owner} mesh {mesh} lacks UV set {set} required by material {material}"
                    )));
                }
            }
        }
        #[cfg(feature = "2d")]
        for (owner, image, expected) in self.tile_atlases {
            check_stop(stop)?;
            let actual = self
                .image_extents
                .get(&image)
                .ok_or_else(|| cooker.missing_product(image, Some(owner)))?;
            if *actual != expected {
                return Err(cooker.asset(owner.source_id())?.error(format!(
                    "tileset declares {}x{} for '{}', whose cooked extent is {}x{}",
                    expected.width,
                    expected.height,
                    cooker.asset(image.source_id())?.record.path(),
                    actual.width,
                    actual.height
                )));
            }
        }
        for check in self.tile_surface_maps {
            check_stop(stop)?;
            let albedo_extent = self
                .image_extents
                .get(&check.albedo)
                .ok_or_else(|| cooker.missing_product(check.albedo, Some(check.owner)))?;
            let map_extent = self
                .image_extents
                .get(&check.map)
                .ok_or_else(|| cooker.missing_product(check.map, Some(check.owner)))?;
            if map_extent != albedo_extent {
                return Err(cooker.asset(check.owner.source_id())?.error(format!(
                    "tileset {} '{}' has extent {}x{}, which does not match albedo extent {}x{}",
                    check.role.label(),
                    cooker.asset(check.map.source_id())?.record.path(),
                    map_extent.width,
                    map_extent.height,
                    albedo_extent.width,
                    albedo_extent.height
                )));
            }
            let &(format, color_space) = self
                .image_meta
                .get(&check.map)
                .ok_or_else(|| cooker.missing_product(check.map, Some(check.owner)))?;
            if color_space != ImageColorSpace::Linear {
                return Err(cooker.asset(check.owner.source_id())?.error(format!(
                    "tileset {} '{}' must use Linear color space, found {color_space:?}",
                    check.role.label(),
                    cooker.asset(check.map.source_id())?.record.path(),
                )));
            }
            if format.is_hdr() {
                return Err(cooker.asset(check.owner.source_id())?.error(format!(
                    "tileset {} '{}' uses HDR format {format:?}, which is unsupported for 2D lighting maps",
                    check.role.label(),
                    cooker.asset(check.map.source_id())?.record.path(),
                )));
            }
            let valid_channels = match check.role {
                TileSurfaceMapRole::Normal => !matches!(format, ImageFormat::Bc4),
                TileSurfaceMapRole::SpecularRoughness | TileSurfaceMapRole::Mask => !matches!(
                    format,
                    ImageFormat::Bc4
                        | ImageFormat::Bc5
                        | ImageFormat::Etc2Rgb8Unorm
                        | ImageFormat::Etc2Rgb8UnormSrgb
                ),
            };
            if !valid_channels {
                return Err(cooker.asset(check.owner.source_id())?.error(format!(
                    "tileset {} '{}' uses {format:?}, which lacks required channels",
                    check.role.label(),
                    cooker.asset(check.map.source_id())?.record.path(),
                )));
            }
        }
        for (owner, index, page) in self.fret_atlas_pages {
            check_stop(stop)?;
            let actual = self
                .image_extents
                .get(&page.image)
                .ok_or_else(|| cooker.missing_product(page.image, Some(owner)))?;
            if *actual != page.size {
                return Err(cooker.asset(owner.source_id())?.error(format!(
                    "Fret atlas {owner} page {index} declares {}x{} for image {}, whose cooked extent is {}x{}",
                    page.size.width, page.size.height, page.image, actual.width, actual.height
                )));
            }
        }
        for ((mesh, weights), (owner, node)) in self.morphs {
            check_stop(stop)?;
            let targets = self.mesh_morph_counts.get(&mesh).copied().unwrap_or(0);
            if weights != targets {
                return Err(cooker.asset(owner.source_id())?.error(format!(
                    "model {owner} node {node} provides {weights} morph weights for mesh {mesh} with {targets} targets"
                )));
            }
        }
        let mut skeletons = BTreeMap::new();
        for ((mesh, skeleton, joints), owner) in self.skins {
            check_stop(stop)?;
            let payload = |reference| {
                pack.get(&reference)
                    .map(|payload| payload.bytes.as_slice())
                    .ok_or_else(|| cooker.missing_product(reference, Some(owner)))
            };
            let asset = cooker.asset(owner.source_id())?;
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
        for map in self.tilemaps {
            check_stop(stop)?;
            let tileset = map.tileset;
            let asset = self
                .tilesets
                .get(&tileset)
                .ok_or_else(|| cooker.missing_product(tileset, Some(map.owner)))?;
            let tiles = asset.tiles.len();
            if usize::from(map.largest_cell) > tiles {
                return Err(cooker.asset(map.owner.source_id())?.error(format!(
                    "tilemap on {} in product {} selects tile {} from tileset '{}' with {tiles} tiles",
                    map.entity, map.owner, map.largest_cell, map.tileset
                )));
            }
            if let Some((source, intent)) = map.terrain {
                let scene = cooker.asset(map.owner.source_id())?;
                let expected = intent.resolve_tilemap(&source, asset).map_err(|error| {
                    scene.error(format!(
                        "invalid tilemap terrain intent on {} in product {} for tileset '{}': {error}",
                        map.entity, map.owner, map.tileset
                    ))
                })?;
                if let Some(index) = source
                    .cells
                    .0
                    .iter()
                    .zip(&expected)
                    .position(|(a, b)| a != b)
                {
                    return Err(scene.error(format!(
                        "stale TilemapSource.cells[{index}] on {} in product {}: found {}, expected {} from TilemapTerrainIntent and tileset '{}' (seed {})",
                        map.entity, map.owner, source.cells.0[index], expected[index], map.tileset, intent.seed
                    )));
                }
            }
        }
        for (id, references) in self.sprite_animations {
            check_stop(stop)?;
            let asset = cooker.asset(id)?;
            let set = pack
                .get(&AssetProductRef::primary(id))
                .map(|payload| SpriteAnimationSet::from_cooked(&payload.bytes))
                .transpose()
                .map_err(|error| asset.error(error))?;
            for reference in references {
                check_stop(stop)?;
                if let Err(error) = validate_sprite_animation_clip(
                    reference.entity,
                    id,
                    &reference.clip,
                    set.as_ref(),
                ) {
                    return Err(cooker
                        .asset(reference.owner.source_id())?
                        .error(format!("{error} in product {}", reference.owner)));
                }
            }
        }
        for stream in self.audio_streams {
            check_stop(stop)?;
            let clip = AssetProductRef::primary(stream.clip);
            let (codec, _) = *self
                .audio_products
                .get(&clip)
                .ok_or_else(|| cooker.missing_product(clip, Some(stream.owner)))?;
            if !matches!(codec, AudioCodec::OggVorbis | AudioCodec::Opus) {
                return Err(cooker.asset(stream.owner.source_id())?.error(format!(
                    "AudioStreamPlayer on {} field '{}' in product {} requires Ogg Vorbis or Opus audio, got {codec:?} from '{}'",
                    stream.entity, stream.field, stream.owner, stream.clip
                )));
            }
        }
        for (&owner, payload) in &pack {
            check_stop(stop)?;
            for &dependency in &payload.dependencies {
                check_stop(stop)?;
                if let Some(&(_, false)) = self.audio_products.get(&dependency) {
                    return Err(cooker.asset(owner.source_id())?.error(format!(
                        "product {owner} requires audio {dependency} as an immediate static clip, exceeding the static PCM limit"
                    )));
                }
            }
        }
        #[cfg(feature = "3d")]
        let (pso_manifest, pso_manifest_cooked) = {
            let pso = self.pso.manifest(&self.meshes, &self.models, &pack, stop)?;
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
                let source = cooker.asset(id)?;
                let path = cooker
                    .scope
                    .relative_path(source.record.path())
                    .ok_or_else(|| source.error("cooked source is outside the asset root"))?;
                let path = AssetSourcePath::new(path).map_err(|error| source.error(error))?;
                Ok((id, path))
            })
            .collect::<Result<_, DeliveryError>>()?;
        // Publish import diagnostics through the Cook report on both misses and hits.
        cooker.cache_warnings.extend(self.texture_warnings);
        Ok(Pack {
            policy: self.policy,
            limits: cooker.limits,
            products: pack,
            paths,
            pso_manifest,
            pso_manifest_cooked,
        })
    }
}

struct PackedProducts<'a>(&'a BTreeMap<AssetProductRef, Payload>);
impl ResolveProduct for PackedProducts<'_> {
    type Entry = Payload;
    fn lookup_product(&self, key: AssetProductRef) -> Option<(&Payload, NpakEntryKind)> {
        self.0.get(&key).map(|entry| (entry, entry.kind))
    }
}

#[test]
fn derived_hulls_charge_only_distinct_links_before_expansion() {
    let id = AssetId::try_from_bytes([1; 16]).unwrap();
    let first = AssetProductRef::primary(id);
    let second = AssetProductRef::named(id, "next").unwrap();
    let mut targets = BTreeSet::new();
    let mut remaining = 1;
    reserve_hull(&mut targets, first, &mut remaining).unwrap();
    reserve_hull(&mut targets, first, &mut remaining).unwrap();
    assert!(reserve_hull(&mut targets, second, &mut remaining).is_err());
    assert_eq!(targets, BTreeSet::from([first]));
}
