use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, hash_map::Entry},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use nara_app::{App, RealTime, RuntimeInstance};
#[cfg(test)]
use nara_asset::ProjectAssetDatabase;
use nara_asset::{
    AssetBatch, AssetPlugin, AssetProductRef, AssetServer, AssetSlot, Assets, Handle, TextureRef,
    allocate_anonymous_handle, image::ImageFormat,
};
#[cfg(test)]
use nara_core::vfs::DirAssetSource;
use nara_core::{Aabb3d, Affine2, Affine3A, AssetId, Color, EntityUuid, Vec2, Vec3};
use nara_ecs::{Component, Entity, EntityWorldMut, World};
use nara_editor_core::viewport::{
    LocalBounds2D, PickAlphaMask2D, PickCandidate2D, PickClipMask2D, PickEntry2D, PickOrder2D,
    PickTileGrid2D, Preview2dSupportReport, Preview3dParityReport, Preview3dSkippedEntry,
    Preview3dViewMode, ViewportCamera2D,
};
use nara_editor_core::viewport3d::ViewportCamera3D;
use nara_editor_core::{SceneChangeSet, animation_timeline::PropertyAnimationClip};
use nara_editor_gizmo::{
    ColliderOverlay3d, LightOverlay3d, OverlayFrame, OverlayPrimitive, OverlayStroke,
};
use nara_reflect::Schema;
use nara_render_2d::{
    FlatViewPlugin,
    material::{AlphaMode, BlendMode, ShaderMaterial2d},
    sprite::{NineSlice, PainterOrder, Sprite, SpriteScaleMode, painter_hierarchy_root},
    sprite_render::{SpriteRenderPlugin, SpriteRenderStats},
    tilemap::{
        TileCell, TileCoord, TileDefinition, TileIndex, TileLayer, TileSet, TileSetMapHandles,
        Tilemap,
    },
};
use nara_render_3d::{
    CameraShading3d, Mesh3d, NotShadowCaster, NotShadowReceiver, Render3dCorePlugin, RenderLayers,
    RenderQualityTier, StandardMaterial,
};
use nara_render_core::{
    Extent2d, ExtractedViews, RenderImage2d, RenderImagePacket, RenderPlugin, RenderTarget,
    ViewMapping2d, ViewportRect, build_image_render_frame_packet,
    gpu::RenderInput,
    image::{ImageAsset, ImagePlugin, ImagePreparePlugin},
};
use nara_render_data::{Camera, CameraProjection, CanvasGroup2d, ClipMask2d, TextureRegion};
use nara_scene::components::{
    AmbientLight, CameraKind, CameraSource, Collider3dSource, DirectionalLight, ModelScene3dSource,
    PointLight, SkyboxSource, SpotLight, TilemapSource,
};
use nara_scene::{
    authoring::{ColliderSource, SceneDocument, SceneEntity, SpriteSource},
    spatial::{
        ChildOf, EulerRot, GlobalRenderOrder2d, GlobalTransform, InheritedVisibility, OriginExempt,
        RenderOrder2d, SpatialAffineOverride, SpatialPlugin, Transform, Visibility,
        effective_sub_order_2d, is_origin_exempt,
    },
};

use crate::{PreviewAssets, PreviewError, PreviewStamp};
use nara_scene::components::{Sprite3dSource, SpriteAnimatorSource};
use nara_sprite_3d::Sprite3d;
use nara_sprite_anim::{
    Clip, SpriteAnimationPlugin, SpriteAnimationSet, SpriteAnimator, SpriteFrameState,
};

mod lighting2d;
mod shaded;
#[cfg(test)]
mod tests;

use lighting2d::{Lighting2dRow, PreviewCameraLighting2d};
use shaded::ShadedScene;

#[derive(Component)]
struct PreviewEntity {
    id: EntityUuid,
    // Keep the authored value next to the handle for constant-time eye toggles.
    authored_visibility: Visibility,
}

#[derive(Component)]
struct CachedTileCells(Arc<[u16]>);

type AlphaPixels = (u32, u32, Arc<[u8]>);

/// ECS preview of the expanded authoring scene, with staged assets and its own cameras.
pub struct PreviewScene {
    /// Draw the submitted AI snapshot in either viewport. Off by default.
    pub ai: bool,
    pub(crate) ai_overlay: nara_render_frame::AiOverlaySnapshot,
    full_rebuilds: u64,
    runtime: RuntimeInstance,
    camera: Entity,
    shaded: ShadedScene,
    target: Handle<RenderImage2d>,
    projection: Option<(ViewportCamera2D, Extent2d)>,
    document: Option<SceneDocument>,
    flipbook_preview: Option<(Entity, SpriteFrameState)>,
    animation: Option<(PreviewStamp, EntityUuid, PropertyAnimationClip, Duration)>,
    hidden: BTreeSet<EntityUuid>,
    asset_root: Option<PathBuf>,
    entities: HashMap<EntityUuid, Entity>,
    lighting_2d: PreviewCameraLighting2d,
    support_2d: Preview2dSupportReport,
    skipped_3d: Vec<Preview3dSkippedEntry>,
    asset_errors: BTreeMap<AssetProductRef, String>,
    parity_3d: Preview3dParityReport,
    tilesets: HashMap<AssetProductRef, PreviewTileset>,
    invalid_tilemaps: BTreeSet<EntityUuid>,
    images: HashMap<AssetId, PreviewImage>,
    image_alpha_by_handle: HashMap<Handle<ImageAsset>, AlphaPixels>,
    materials: HashMap<AssetId, ShaderMaterial2d>,
    pick_scene_revision: u64,
    #[cfg(test)]
    source_assets: PreviewAssets,
}

struct PreviewImage {
    handle: Handle<ImageAsset>,
    alpha_pixels: Option<AlphaPixels>,
}

#[derive(PartialEq)]
struct PreviewTileset {
    handle: Handle<TileSet>,
    visual: TileSet,
    definitions: Arc<[TileDefinition]>,
}

impl PreviewScene {
    pub fn new() -> Result<Self, PreviewError> {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            ImagePlugin,
            SpatialPlugin,
            RenderPlugin::default(),
            FlatViewPlugin,
            ImagePreparePlugin,
            SpriteRenderPlugin,
            SpriteAnimationPlugin,
            Render3dCorePlugin,
        ))?;
        crate::gpu::enable_pass_profiling(&mut app)?;
        let target = RenderImage2d::allocate_handle()?;
        let camera = app
            .world_mut()?
            .spawn((
                Camera {
                    target: RenderTarget::Image(target),
                    clear_color: Some(Color::rgb(0.018, 0.024, 0.035)),
                    ..Camera::default()
                },
                Transform::IDENTITY,
            ))
            .id();
        let shaded = ShadedScene::new(app.world_mut()?, target)?;
        Ok(Self {
            ai: false,
            ai_overlay: Default::default(),
            full_rebuilds: 0,
            runtime: RuntimeInstance::start(app)?,
            camera,
            shaded,
            target,
            projection: None,
            document: None,
            flipbook_preview: None,
            animation: None,
            hidden: Default::default(),
            asset_root: None,
            entities: HashMap::new(),
            lighting_2d: PreviewCameraLighting2d::default(),
            support_2d: Preview2dSupportReport::default(),
            skipped_3d: Vec::new(),
            asset_errors: BTreeMap::new(),
            parity_3d: Preview3dParityReport::default(),
            tilesets: HashMap::new(),
            invalid_tilemaps: BTreeSet::new(),
            images: HashMap::new(),
            image_alpha_by_handle: HashMap::new(),
            materials: HashMap::new(),
            pick_scene_revision: 0,
            #[cfg(test)]
            source_assets: PreviewAssets::default(),
        })
    }

    pub const fn pick_revision(&self) -> u64 {
        self.pick_scene_revision
    }

    pub const fn full_rebuilds(&self) -> u64 {
        self.full_rebuilds
    }

    #[cfg(test)]
    pub(crate) fn set_document(
        &mut self,
        document: &SceneDocument,
        assets: Option<(&DirAssetSource, &ProjectAssetDatabase)>,
    ) -> Result<(), PreviewError> {
        let prepared = assets
            .map(|(source, database)| {
                PreviewAssets::load(document, source, database, &self.source_assets)
            })
            .transpose()?;
        self.install_document(document, prepared.as_ref())?;
        self.source_assets = prepared.unwrap_or_default();
        Ok(())
    }

    /// Returns true when the caller must install the incoming document.
    pub fn sync_hidden(
        &mut self,
        hidden: &std::collections::BTreeSet<EntityUuid>,
    ) -> Result<bool, PreviewError> {
        if self.hidden.is_empty() && hidden.is_empty() {
            return Ok(false);
        }
        // Stage the delta before writing. Tab switches can introduce IDs that are
        // not yet installed, or retire a previously hidden entity.
        let mut changes = Vec::new();
        for &id in self.hidden.symmetric_difference(hidden) {
            let Some(&entity) = self.entities.get(&id) else {
                self.hidden.clone_from(hidden);
                self.document = None;
                return Ok(true);
            };
            let visibility = if hidden.contains(&id) {
                Visibility::Hidden
            } else {
                self.world()
                    .get::<PreviewEntity>(entity)
                    .expect("installed entity")
                    .authored_visibility
            };
            changes.push((id, entity, visibility));
        }
        if changes.is_empty() {
            return Ok(false);
        }
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                for &(_, entity, visibility) in &changes {
                    if world.get::<Visibility>(entity) != Some(&visibility) {
                        world.entity_mut(entity).insert(visibility);
                    }
                }
            })
        })?;
        self.propagate_scene()?;
        for (id, _, _) in changes {
            if hidden.contains(&id) {
                self.hidden.insert(id);
            } else {
                self.hidden.remove(&id);
            }
        }
        Ok(false)
    }

    pub fn install_document(
        &mut self,
        document: &SceneDocument,
        assets: Option<&PreviewAssets>,
    ) -> Result<(), PreviewError> {
        self.full_rebuilds += 1;
        let root = assets.and_then(|assets| assets.root.as_deref());
        let same_root = self.asset_root.as_deref() == root;
        let same_document = self.document.as_ref() == Some(document);

        if !same_document {
            document.validate()?;
        }
        let mut rows = document
            .entities
            .iter()
            .map(SceneRow::read)
            .collect::<Result<Vec<_>, _>>()?;

        for row in &mut rows {
            if self.hidden.contains(&row.id) {
                row.visibility = Visibility::Hidden;
            }
        }
        let mut images = HashMap::new();
        let mut materials = HashMap::new();
        let mut pending = Vec::new();
        let mut tilesets = HashMap::new();
        if let Some(assets) = assets {
            let installed = self.runtime.world().resource::<Assets<ImageAsset>>();
            for row in &rows {
                let sprite = row.sprite.as_ref();
                let normal = sprite
                    .and_then(|sprite| sprite.normal_map)
                    .filter(|key| key.is_primary())
                    .map(|key| key.source_id());
                let sky = row
                    .sky
                    .and_then(|sky| sky.image)
                    .filter(|key| key.is_primary())
                    .map(|key| key.source_id())
                    .filter(|id| assets.images.contains_key(id));
                let tileset_images = row
                    .map
                    .as_ref()
                    .and_then(|map| assets.tilesets.get(&map.tileset))
                    .map(nara_asset::tilemap::TileSetAsset::image_dependencies)
                    .into_iter()
                    .flatten();
                for id in sprite
                    .and_then(|sprite| sprite.image)
                    .filter(|key| key.is_primary())
                    .map(|key| key.source_id())
                    .into_iter()
                    .chain(normal)
                    .chain(sky)
                    .chain(tileset_images)
                {
                    if let Entry::Vacant(entry) = images.entry(id) {
                        let Some(prepared) = assets.images.get(&id) else {
                            if assets.errors.contains_key(&AssetProductRef::primary(id)) {
                                continue;
                            }
                            return Err(PreviewError::UnpreparedAsset(id));
                        };
                        let handle = match self.images.get(&id).filter(|_| same_root) {
                            Some(cached) => cached.handle,
                            None => allocate_anonymous_handle()?,
                        };
                        let unchanged = installed.get(handle).is_some_and(|previous| {
                            previous.content_hash() == prepared.content_hash()
                        });
                        if !unchanged {
                            pending.push((handle, prepared.clone()));
                        }
                        let alpha_pixels = if unchanged {
                            self.images
                                .get(&id)
                                .filter(|_| same_root)
                                .and_then(|cached| cached.alpha_pixels.clone())
                                .or_else(|| rgba8_alpha_pixels(prepared))
                        } else {
                            rgba8_alpha_pixels(prepared)
                        };
                        entry.insert(PreviewImage {
                            handle,
                            alpha_pixels,
                        });
                    }
                }
                if let Some(id) = sprite.and_then(|sprite| sprite.material)
                    && let Entry::Vacant(entry) = materials.entry(id)
                {
                    let binding = assets
                        .material(id)
                        .ok_or(PreviewError::UnpreparedAsset(id))?;
                    entry.insert(binding.clone());
                }
            }
        }
        let mut invalid_tilemaps = BTreeSet::new();
        if let Some(assets) = assets {
            for row in &mut rows {
                let Some(map) = &row.map else { continue };
                let Some(source) = assets.tilesets.get(&map.tileset) else {
                    continue;
                };
                if assets.tilemap_errors.contains_key(&row.id)
                    || map
                        .validate()
                        .and_then(|()| map.validate_tile_indices(source.tiles.len()))
                        .is_err()
                {
                    invalid_tilemaps.insert(row.id);
                    continue;
                }
                if let Entry::Vacant(entry) = tilesets.entry(map.tileset) {
                    let Some(atlas_image) = images.get(&source.image) else {
                        continue;
                    };
                    let map_handles = TileSetMapHandles {
                        normal_map: source
                            .maps
                            .normal_map
                            .and_then(|id| images.get(&id))
                            .map(|image| image.handle),
                        specular_roughness_map: source
                            .maps
                            .specular_roughness_map
                            .and_then(|id| images.get(&id))
                            .map(|image| image.handle),
                        mask_map: source
                            .maps
                            .mask_map
                            .and_then(|id| images.get(&id))
                            .map(|image| image.handle),
                    };
                    let visual =
                        TileSet::from_asset_with_maps(atlas_image.handle, source, map_handles)
                            .map_err(|error| PreviewError::Tilemap(error.to_string()))?;
                    let previous = self.tilesets.get(&map.tileset);
                    let handle = match previous {
                        Some(previous) => previous.handle,
                        None => allocate_anonymous_handle()?,
                    };
                    let definitions = previous
                        .filter(|previous| *previous.definitions == source.tiles[..])
                        .map_or_else(
                            || Arc::from(source.tiles.as_slice()),
                            |previous| Arc::clone(&previous.definitions),
                        );
                    entry.insert(PreviewTileset {
                        handle,
                        visual,
                        definitions,
                    });
                }
                row.tileset = tilesets
                    .get(&map.tileset)
                    .map(|set| (set.handle, Arc::clone(&set.definitions)));
            }
        }
        let retired = self
            .images
            .iter()
            .filter_map(|(id, previous)| {
                images
                    .get(id)
                    .is_none_or(|image| image.handle != previous.handle)
                    .then_some(previous.handle)
            })
            .collect::<Vec<_>>();

        if !same_document
            || !pending.is_empty()
            || !retired.is_empty()
            || self.tilesets != tilesets
            || self.invalid_tilemaps != invalid_tilemaps
            || self.materials != materials
            || self.shaded.models_changed(assets)
        {
            self.shaded
                .prepare_rows(self.world(), &self.entities, assets, &mut rows)?;
            let mut batch = AssetBatch::default();
            for (id, set) in &tilesets {
                if self
                    .tilesets
                    .get(id)
                    .is_none_or(|old| old.visual != set.visual)
                {
                    batch.stage(set.handle, Some(set.visual.clone()));
                }
            }
            for (id, set) in &self.tilesets {
                if !tilesets.contains_key(id) {
                    batch.stage(set.handle, None);
                }
            }
            for (handle, value) in pending {
                batch.stage(handle, Some(value));
            }
            for handle in retired {
                batch.stage(handle, None);
            }
            let catalogue = self
                .shaded
                .stage_products(self.world(), assets, &mut batch)?;
            self.runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        batch.commit(world)?;
                        if let Some(server) = catalogue {
                            world.insert_resource(server);
                            self.shaded.adopt_products(assets);
                        }
                        let live: HashSet<_> = rows.iter().map(|row| row.id).collect();
                        let removed: Vec<_> = self
                            .entities
                            .keys()
                            .copied()
                            .filter(|id| !live.contains(id))
                            .collect();
                        self.lighting_2d.sync_rows(&rows, &removed);
                        apply_rows(
                            world,
                            &mut self.entities,
                            rows,
                            &images,
                            &materials,
                            &removed,
                            &mut self.shaded,
                        );
                        Ok::<(), PreviewError>(())
                    })
                })?
                .output?;
            self.propagate_scene()?;
        }
        self.tilesets = tilesets;
        self.invalid_tilemaps = invalid_tilemaps;
        self.image_alpha_by_handle = images
            .values()
            .filter_map(|image| {
                image
                    .alpha_pixels
                    .as_ref()
                    .map(|alpha| (image.handle, alpha.clone()))
            })
            .collect();
        self.images = images;
        self.materials = materials;
        if !same_root {
            self.asset_root = root.map(Path::to_path_buf);
        }
        self.asset_errors = assets
            .map(|assets| {
                assets
                    .errors
                    .iter()
                    .map(|(&key, error)| (key, error.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        if !same_document {
            self.support_2d = Preview2dSupportReport::inspect_document(document);
            self.skipped_3d = Preview3dParityReport::skipped_components_for_document(document);
            self.document = Some(document.clone());
        }
        self.refresh_parity_3d();
        if !same_root || !same_document {
            self.ai_overlay = Default::default();
        }
        Ok(())
    }

    /// Only validated session deltas enter this path. A new asset binding needs the full
    /// staging pass so missing resources cannot partially publish a document.
    pub fn install_changes(
        &mut self,
        document: &SceneDocument,
        assets: &PreviewAssets,
        changes: &SceneChangeSet,
    ) -> Result<(), PreviewError> {
        if changes.structural_reset
            || self.asset_root != assets.root
            || self.shaded.models_changed(Some(assets))
        {
            self.install_document(document, Some(assets))?;
            if changes.structural_reset {
                self.clear_ai_overlay();
            }
            return Ok(());
        }
        let mut rows = Vec::with_capacity(changes.added.len() + changes.updated.len());
        let mut tilemap_validity_updates = Vec::new();
        for id in changes.added.iter().chain(&changes.updated) {
            let Ok(index) = document
                .entities
                .binary_search_by_key(id, |entity| entity.id)
            else {
                return self.install_document(document, Some(assets));
            };
            let mut row = SceneRow::read(&document.entities[index])?;
            if self.hidden.contains(id) {
                row.visibility = Visibility::Hidden;
            }
            if let Some(map) = &row.map {
                if let Some(set) = self.tilesets.get(&map.tileset) {
                    let Some(source) = assets.tilesets.get(&map.tileset) else {
                        return self.install_document(document, Some(assets));
                    };
                    if *set.definitions != source.tiles[..] || set.visual.maps() != source.maps {
                        return self.install_document(document, Some(assets));
                    }
                    if assets.tilemap_errors.contains_key(&row.id)
                        || map
                            .validate()
                            .and_then(|()| map.validate_tile_indices(source.tiles.len()))
                            .is_err()
                    {
                        tilemap_validity_updates.push((row.id, true));
                    } else {
                        row.tileset = Some((set.handle, Arc::clone(&set.definitions)));
                        tilemap_validity_updates.push((row.id, false));
                    }
                } else if assets.tilesets.contains_key(&map.tileset)
                    || !assets.errors.contains_key(&map.tileset)
                {
                    return self.install_document(document, Some(assets));
                }
            } else {
                tilemap_validity_updates.push((row.id, false));
            }
            if let Some(sprite) = &row.sprite {
                let missing_primary = |id: AssetId| {
                    !self.images.contains_key(&id)
                        && (assets.images.contains_key(&id)
                            || !assets.errors.contains_key(&AssetProductRef::primary(id)))
                };
                let missing_image = |key: AssetProductRef| {
                    if key.is_primary() {
                        missing_primary(key.source_id())
                    } else {
                        self.world()
                            .get_resource::<AssetServer>()
                            .and_then(|server| server.get_product_handle::<ImageAsset>(key))
                            .is_none()
                            && (assets.surfaces.images.contains_key(&key)
                                || !assets.errors.contains_key(&key))
                    }
                };
                if sprite.image.is_some_and(missing_image)
                    || sprite.normal_map.is_some_and(missing_image)
                    || sprite
                        .material
                        .is_some_and(|id| !self.materials.contains_key(&id))
                {
                    return self.install_document(document, Some(assets));
                }
            }
            rows.push(row);
        }
        if !rows.is_empty() || !changes.removed.is_empty() {
            self.shaded
                .prepare_rows(self.world(), &self.entities, Some(assets), &mut rows)?;
            self.runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    self.lighting_2d.sync_rows(&rows, &changes.removed);
                    apply_rows(
                        world,
                        &mut self.entities,
                        rows,
                        &self.images,
                        &self.materials,
                        &changes.removed,
                        &mut self.shaded,
                    )
                })
            })?;
            for id in &changes.removed {
                self.invalid_tilemaps.remove(id);
            }
            for (id, invalid) in tilemap_validity_updates {
                if invalid {
                    self.invalid_tilemaps.insert(id);
                } else {
                    self.invalid_tilemaps.remove(&id);
                }
            }
            self.support_2d = Preview2dSupportReport::inspect_document(document);
            self.skipped_3d = Preview3dParityReport::skipped_components_for_document(document);
            self.asset_errors = assets
                .errors
                .iter()
                .map(|(&key, error)| (key, error.to_string()))
                .collect();
            self.document = None;
            self.propagate_scene()?;
        }
        Ok(())
    }

    // Animate a handful of preview ECS components. Restore skipped or previously bound
    // rows from the expanded authored scene on every binding or revision change.
    pub fn preview_animation(
        &mut self,
        document: &SceneDocument,
        stamp: PreviewStamp,
        preview: Option<(EntityUuid, &PropertyAnimationClip, Duration)>,
    ) -> Result<bool, PreviewError> {
        use nara_animation::PropertyAnimationError;
        use nara_editor_core::animation_timeline::KeyframeValue::*;
        use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment::Field, SchemaValue};
        let next = preview.map(|(target, clip, time)| (stamp, target, clip.clone(), time));
        if self.animation == next {
            return Ok(false);
        }
        let mut rows = BTreeMap::new();
        for (_, root, clip, _) in self.animation.iter().chain(next.iter()) {
            for track in clip.tracks() {
                let id = track.target_child.map_or(*root, |child| {
                    document.animation_targets.resolve(*root, child)
                });
                if let Ok(index) = document.entities.binary_search_by_key(&id, |row| row.id) {
                    let row = rows
                        .entry(id)
                        .or_insert_with(|| document.entities[index].clone());
                    if track.component.as_str() == Transform::COMPONENT_ID
                        && !row.components.contains_key(&track.component)
                        && let Some(pose) = SceneRow::read(row)?.preview_transform()
                    {
                        row.set(&pose).map_err(|source| PreviewError::Component {
                            entity: id,
                            component: Transform::COMPONENT_ID,
                            source,
                        })?;
                    }
                }
            }
        }
        if let Some((root, clip, elapsed)) = preview {
            // PropertyBatch is private to the runtime. Match its three rotation families
            // after UUID resolution, including quaternion member tracks, before any write.
            let mut rotations = BTreeMap::new();
            for track in clip.tracks() {
                if track.component.as_str() != Transform::COMPONENT_ID {
                    continue;
                }
                let family = match track.path.segments() {
                    [Field(name)]
                        if matches!(
                            name.as_str(),
                            "rotation" | "rotation_z" | "rotation_euler"
                        ) =>
                    {
                        name.as_str()
                    }
                    [Field(name), Field(axis)]
                        if name == "rotation" && matches!(axis.as_str(), "x" | "y" | "z" | "w") =>
                    {
                        "rotation"
                    }
                    _ => continue,
                };
                let id = track.target_child.map_or(root, |child| {
                    document.animation_targets.resolve(root, child)
                });
                if let Some(&entity) = self.entities.get(&id)
                    && rotations
                        .insert(entity, family)
                        .is_some_and(|prior| prior != family)
                {
                    return Err(PropertyAnimationError::CompetingRotationTracks { entity }.into());
                }
            }
            let time = elapsed.min(clip.duration());
            let rotation_path = ComponentFieldPath::from_fields(["rotation"]);
            for track in clip.tracks() {
                let Some(component) = rows
                    .get_mut(&track.target_child.map_or(root, |child| {
                        document.animation_targets.resolve(root, child)
                    }))
                    .and_then(|row| row.components.get_mut(&track.component))
                    .and_then(|component| component.value_mut())
                else {
                    continue;
                };
                let mut path = &track.path;
                let sample = track.sample(time);
                let encoded = match (
                    track.component.as_str(),
                    track.path.top_level_field(),
                    sample.as_ref(),
                ) {
                    (Transform::COMPONENT_ID, Some("rotation_z"), F32(angle)) => {
                        path = &rotation_path;
                        nara_core::Quat::from_rotation_z(*angle).encode()
                    }
                    (Transform::COMPONENT_ID, Some("rotation_euler"), Vec3(angles)) => {
                        path = &rotation_path;
                        nara_core::Quat::from_euler(EulerRot::XYZ, angles.x, angles.y, angles.z)
                            .encode()
                    }
                    (RenderOrder2d::COMPONENT_ID, Some("sort_group"), I64(value)) => {
                        let Ok(value) = i32::try_from(*value) else {
                            continue;
                        };
                        Some(value).encode()
                    }
                    (RenderOrder2d::COMPONENT_ID, Some("y_sort_offset"), F32(value)) => {
                        Some(*value).encode()
                    }
                    (CameraSource::COMPONENT_ID, Some("render_layers"), I64(value)) => {
                        u64::try_from(*value)
                            .map_err(|_| PreviewError::InvalidCamera)?
                            .encode()
                    }
                    (_, _, F32(value)) => value.encode(),
                    (_, _, Vec2(value)) => value.encode(),
                    (_, _, Vec3(value)) => value.encode(),
                    (_, _, Vec4(value)) => value.encode(),
                    (_, _, Quat(value)) => value.encode(),
                    (_, _, Color(value)) => value.encode(),
                    (_, _, I64(value)) => value.encode(),
                    (_, _, Bool(value)) => value.encode(),
                    _ => continue,
                };
                if let Ok(value) = encoded {
                    let _ = component.set_path(path, value);
                }
            }
        }
        let mut updates = Vec::new();
        let server = self.world().get_resource::<AssetServer>();
        for (id, source) in rows {
            if let Some(&entity) = self.entities.get(&id) {
                let row = SceneRow::read(&source)?;
                let sprite = row.renderer_sprite(&self.images, server);
                updates.push((entity, row, sprite));
            }
        }
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                for (entity, sampled, sprite) in updates {
                    self.lighting_2d.sync(sampled.id, &sampled.lighting_2d);
                    self.shaded.sync_camera(&sampled);
                    let mut row = world.entity_mut(entity);
                    set_optional(&mut row, sampled.render_layers);
                    set_optional(&mut row, sampled.render_order_2d);
                    set_optional(&mut row, sprite);
                    sync_preview_transform(&mut row, sampled.preview_transform());
                    sampled.lighting_2d.apply(&mut row);
                }
            })
        })?;
        self.propagate_scene()?;
        self.animation = next;
        Ok(true)
    }

    fn visible_animators(&self) -> impl Iterator<Item = Entity> + '_ {
        let world = self.world();
        let layers = world
            .get::<Camera>(self.shaded.camera)
            .map_or(RenderLayers::DEFAULT, |camera| camera.render_layers);
        let sets = world.resource::<Assets<SpriteAnimationSet>>();
        self.shaded
            .animated
            .values()
            .copied()
            .filter(move |&entity| {
                self.flipbook_preview
                    .as_ref()
                    .is_none_or(|(target, _)| *target != entity)
                    && world
                        .get::<InheritedVisibility>(entity)
                        .is_some_and(|v| v.get())
                    && world
                        .get::<RenderLayers>(entity)
                        .copied()
                        .unwrap_or(RenderLayers::DEFAULT)
                        .intersects(layers)
                    && world
                        .get::<nara_sprite_3d::Sprite3d>(entity)
                        .is_some_and(|s| {
                            s.tint.a > 0.0 && s.size.is_finite() && s.size.min_element() > 0.0
                        })
                    && world.get::<SpriteAnimator>(entity).is_some_and(|a| {
                        a.is_playing()
                            && sets
                                .get(a.set())
                                .and_then(|set| set.get(a.clip()))
                                .is_some_and(|clip| clip.frames().len() > 1)
                    })
            })
    }

    pub fn has_active_3d_flipbooks(&self) -> bool {
        self.projection.is_none() && self.visible_animators().next().is_some()
    }

    /// A clock tick only invalidates the viewport when it crosses a visible frame boundary.
    pub fn tick_3d_flipbooks(&mut self, delta: Duration) -> Result<bool, PreviewError> {
        if delta.is_zero() || self.projection.is_some() {
            return Ok(false);
        }
        let before: Vec<_> = self
            .visible_animators()
            .map(|e| (e, self.world().get::<SpriteFrameState>(e).cloned()))
            .collect();
        if before.is_empty() {
            return Ok(false);
        }
        self.drive_preview(delta)?;
        let changed = before
            .iter()
            .any(|(e, state)| self.world().get::<SpriteFrameState>(*e) != state.as_ref());
        if changed {
            self.pick_scene_revision = self.pick_scene_revision.wrapping_add(1);
        }
        Ok(changed)
    }

    /// Sample the unsaved clip independently of the installed asset and playback clock.
    pub fn preview_flipbook(
        &mut self,
        preview: Option<(EntityUuid, &Clip, Duration)>,
    ) -> Result<bool, PreviewError> {
        let next = preview.and_then(|(id, clip, time)| {
            let entity = *self.entities.get(&id)?;
            self.world().get::<Sprite3d>(entity)?;
            let sample = clip.sample(time);
            Some((
                entity,
                SpriteFrameState {
                    region: Some(sample.region),
                    layout: clip.frames()[sample.index].layout().cloned(),
                    frame_index: sample.index as u32,
                },
            ))
        });
        if next == self.flipbook_preview {
            return Ok(false);
        }
        let previous = self.flipbook_preview.take();
        if let Some((entity, _)) = previous
            && next.as_ref().is_none_or(|(e, _)| *e != entity)
        {
            self.runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    if let Ok(mut object) = world.get_entity_mut(entity) {
                        if let Some(mut animator) = object.get_mut::<SpriteAnimator>() {
                            animator.resume();
                        } else {
                            object.remove::<SpriteFrameState>();
                        }
                    }
                })
            })?;
            self.runtime.drive(Duration::ZERO)?;
        }
        self.flipbook_preview = next;
        self.apply_flipbook_preview()?;
        self.pick_scene_revision = self.pick_scene_revision.wrapping_add(1);
        Ok(true)
    }

    fn drive_preview(&mut self, delta: Duration) -> Result<(), PreviewError> {
        self.runtime.drive(delta)?;
        // Even a zero-duration render drive resamples the resident animation set.
        self.apply_flipbook_preview()
    }

    fn apply_flipbook_preview(&mut self) -> Result<(), PreviewError> {
        let Some((entity, frame)) = &self.flipbook_preview else {
            return Ok(());
        };
        if self.world().get::<Sprite3d>(*entity).is_none() {
            self.flipbook_preview = None;
            return Ok(());
        }
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut object = world.entity_mut(*entity);
                if let Some(mut animator) = object.get_mut::<SpriteAnimator>() {
                    animator.pause();
                }
                object.insert(frame.clone());
            })
        })?;
        Ok(())
    }

    fn propagate_scene(&mut self) -> Result<(), PreviewError> {
        self.drive_preview(Duration::ZERO)?;
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                self.shaded.update_studio(world, &self.entities);
                self.lighting_2d.apply(world, &self.entities, self.camera);
            })
        })?;
        self.refresh_parity_3d();
        self.pick_scene_revision = self.pick_scene_revision.wrapping_add(1);
        Ok(())
    }

    fn refresh_parity_3d(&mut self) {
        let live =
            self.shaded
                .live_observations(self.runtime.world(), &self.entities, &self.asset_errors);
        let mut report = Preview3dParityReport::from_document_and_live(
            None,
            self.shaded.view_mode(),
            self.shaded.quality_tier(),
            live,
        );
        report.skipped_components = self.skipped_3d.clone();
        self.parity_3d = report;
    }

    pub fn support_2d(&self) -> &Preview2dSupportReport {
        &self.support_2d
    }

    pub fn parity_3d(&self) -> &Preview3dParityReport {
        &self.parity_3d
    }

    pub const fn view_mode_3d(&self) -> Preview3dViewMode {
        self.shaded.view_mode()
    }

    pub fn set_view_mode_3d(&mut self, mode: Preview3dViewMode) -> Result<(), PreviewError> {
        if self.shaded.view_mode() == mode {
            return Ok(());
        }
        self.shaded.set_view_mode(mode);
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                self.shaded.update_studio(world, &self.entities);
            })
        })?;
        self.refresh_parity_3d();
        Ok(())
    }

    pub const fn quality_3d(&self) -> RenderQualityTier {
        self.shaded.quality_tier()
    }

    pub fn set_quality_3d(&mut self, tier: RenderQualityTier) -> Result<(), PreviewError> {
        if self.shaded.quality_tier() == tier {
            return Ok(());
        }
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                self.shaded.set_quality_tier(world, tier);
            })
        })?;
        self.refresh_parity_3d();
        Ok(())
    }

    pub fn missing_models(&self) -> impl Iterator<Item = AssetProductRef> + '_ {
        self.shaded.missing_models.values().copied()
    }

    pub(super) fn selected_3d(&self, id: EntityUuid) -> bool {
        self.shaded.selected.contains(&id)
    }

    pub fn render_input_3d(
        &mut self,
        camera: ViewportCamera3D,
        extent: Extent2d,
        shading: CameraShading3d,
        selection: &[EntityUuid],
    ) -> Result<RenderInput, PreviewError> {
        self.runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    self.shaded.prepare_view(
                        world,
                        camera,
                        extent,
                        shading,
                        selection,
                        &self.entities,
                    )?;
                    world
                        .entity_mut(self.camera)
                        .get_mut::<Camera>()
                        .ok_or(PreviewError::MissingCamera)?
                        .enabled = false;
                    Ok::<(), PreviewError>(())
                })
            })?
            .output?;
        self.projection = None;
        self.drive_preview(Duration::ZERO)?;
        self.refresh_parity_3d();
        self.capture(extent)
    }

    pub fn world_3d(&self, id: EntityUuid) -> Option<Affine3A> {
        self.runtime
            .world()
            .get::<GlobalTransform>(*self.entities.get(&id)?)
            .map(GlobalTransform::affine)
    }
    pub fn marker(&self, id: EntityUuid) -> Option<SpatialMarker> {
        self.shaded.markers.get(&id).copied()
    }

    pub(super) fn sprite_quad(
        &self,
        id: EntityUuid,
        pose: Affine3A,
        camera: ViewportCamera3D,
    ) -> Option<nara_render_data_3d::Sprite3dPickQuad> {
        use nara_editor_core::viewport3d::ViewportProjection3D;
        let entity = *self.entities.get(&id)?;
        let world = self.world();
        let sprite = world.get::<Sprite3d>(entity)?;
        let layers = world
            .get::<RenderLayers>(entity)
            .copied()
            .unwrap_or(sprite.render_layers);
        if !layers.intersects(RenderLayers::DEFAULT) {
            return None;
        }
        let transform = GlobalTransform::from_affine(pose);
        let toward = match camera.projection() {
            ViewportProjection3D::Orthographic { .. } => -camera.forward(),
            ViewportProjection3D::Perspective { .. } => camera.position() - transform.translation(),
        };
        let image = match &sprite.image {
            AssetSlot::Inline(image) => Some(image.clone()),
            AssetSlot::Product(key) => self.shaded.surfaces.images.get(key).cloned().map(Arc::new),
            AssetSlot::Handle(handle) => world
                .resource::<Assets<ImageAsset>>()
                .get(*handle)
                .cloned()
                .map(Arc::new),
        };
        sprite.pick_quad(
            entity,
            &transform,
            toward,
            world.get(entity),
            world.get(entity),
            layers,
            image,
        )
    }

    pub(super) fn pick_candidates(
        &self,
        id: EntityUuid,
        marker: SpatialMarker,
        world: Affine3A,
        camera: ViewportCamera3D,
    ) -> impl Iterator<Item = nara_editor_core::viewport3d::PickCandidate3D> + use<> {
        use nara_editor_core::viewport3d::PickCandidate3D;
        let sprite = marker
            .sprite
            .then(|| self.sprite_quad(id, world, camera))
            .flatten()
            .and_then(|quad| PickCandidate3D::from_sprite_3d_quad(id, quad));
        let geometry = self.entities.get(&id).and_then(|&entity| {
            let instance = self.world().get::<shaded::Instance>(entity);
            if marker.sprite && instance.is_none() && self.world().get::<Mesh3d>(entity).is_none() {
                return None;
            }
            let bounds = PickCandidate3D::new(id, marker.bounds, world)?;
            if let Some(instance) = instance
                && !instance.model.triangles.is_empty()
            {
                return Some(bounds.with_triangles(instance.model.triangles.clone()));
            }
            Some(bounds)
        });
        sprite.into_iter().chain(geometry)
    }

    pub fn visible_pose(&self, id: EntityUuid) -> Option<Affine3A> {
        if !self
            .runtime
            .world()
            .get::<InheritedVisibility>(*self.entities.get(&id)?)?
            .get()
        {
            return None;
        }
        presentation_affine(self.world(), *self.entities.get(&id)?)
    }

    /// Whether the authored components suggest the 3D viewport for automatic mode selection.
    pub fn has_3d(&self) -> bool {
        self.shaded
            .markers
            .values()
            .any(|marker| marker.suggests_3d_view)
    }
    pub(super) fn visible_3d(
        &self,
    ) -> impl Iterator<Item = (EntityUuid, SpatialMarker, Affine3A)> + '_ {
        self.shaded
            .markers
            .iter()
            .filter_map(|(&id, &bounds)| Some((id, bounds, self.visible_pose(id)?)))
    }

    pub fn render_input(
        &mut self,
        camera: ViewportCamera2D,
        extent: Extent2d,
    ) -> Result<RenderInput, PreviewError> {
        if self.projection != Some((camera, extent)) {
            let (transform, viewport, viewport_height) = camera_geometry(camera, extent)?;
            self.runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        world
                            .entity_mut(self.shaded.camera)
                            .get_mut::<Camera>()
                            .ok_or(PreviewError::MissingCamera)?
                            .enabled = false;
                        let mut entity = world
                            .get_entity_mut(self.camera)
                            .map_err(|_| PreviewError::MissingCamera)?;
                        let mut camera = entity
                            .get_mut::<Camera>()
                            .ok_or(PreviewError::MissingCamera)?;
                        camera.enabled = true;
                        camera.viewport = Some(viewport);
                        let CameraProjection::Orthographic { height, .. } = &mut camera.projection
                        else {
                            return Err(PreviewError::InvalidCamera);
                        };
                        *height = viewport_height;
                        entity.insert(transform);
                        Ok::<(), PreviewError>(())
                    })
                })?
                .output?;
            self.drive_preview(Duration::ZERO)?;
            self.projection = Some((camera, extent));
        }
        self.capture(extent)
    }

    fn capture(&self, extent: Extent2d) -> Result<RenderInput, PreviewError> {
        let world = self.runtime.world();
        let packet = build_image_render_frame_packet(
            self.runtime.generation().into(),
            world.resource::<RealTime>().frame,
            world.resource::<ExtractedViews>(),
            RenderImagePacket::new(self.target, extent)?,
        )?
        .ok_or(PreviewError::MissingCamera)?;
        Ok(RenderInput::capture(world, packet))
    }

    /// Resolve an authored UUID in the current preview world. Re-resolve after a scene rebuild.
    pub fn entity(&self, id: EntityUuid) -> Option<Entity> {
        self.entities.get(&id).copied()
    }

    /// The source snapshot corresponding to the current ECS preview.
    pub fn document(&self) -> Option<&SceneDocument> {
        self.document.as_ref()
    }

    /// The entity providing fallback studio lighting in the preview world.
    pub fn studio_light(&self) -> Entity {
        self.shaded.studio
    }

    /// The preview-owned cameras in the same world as the authored entities.
    pub fn camera_2d(&self) -> Entity {
        self.camera
    }
    pub fn camera_3d(&self) -> Entity {
        self.shaded.camera
    }

    pub fn world(&self) -> &World {
        self.runtime.world()
    }

    pub fn extraction(&self) -> SpriteRenderStats {
        *self.runtime.world().resource::<SpriteRenderStats>()
    }

    #[cfg(test)]
    pub(crate) fn collect_picks(&self, output: &mut Vec<PickCandidate2D>) {
        let mut entries = Vec::new();
        self.collect_pick_entries(|_| false, &mut entries);
        output.clear();
        output.extend(entries.into_iter().map(|entry| entry.quad));
    }

    /// Collects unified 2D pick entries across sprites and tilemap layers in exact back-to-front
    /// renderer draw order (`layer`, `z`, `sort_key`, descending `sort_y`, hierarchy tie-break).
    pub fn collect_pick_entries(
        &self,
        is_locked: impl Fn(EntityUuid) -> bool,
        output: &mut Vec<PickEntry2D>,
    ) {
        struct StagedPick2D {
            painter: PainterOrder,
            hierarchy: (u32, Vec<usize>),
            entity_index: u32,
            id: EntityUuid,
            entry: PickEntry2D,
        }

        let world = self.runtime.world();
        let max_depth = self.entities.len();
        let mut clip_memo = ClipMaskMemo::default();
        let mut staged: Vec<StagedPick2D> = Vec::new();
        for (&id, &entity) in &self.entities {
            let sprite = world.get::<Sprite>(entity);
            let tilemap = world
                .get::<TilemapSource>(entity)
                .zip(world.get::<Tilemap>(entity));
            if sprite.is_none() && tilemap.is_none() {
                continue;
            }
            let Some(affine) = visible_affine(world, entity) else {
                continue;
            };
            let locked = is_locked(id);
            let mut clip_masks = clip_memo.resolve(world, entity, max_depth);
            let mut path = Vec::new();
            let root = painter_hierarchy_root(world, entity, &mut path);
            let mut hierarchy = (root, path);

            if let Some(sprite) = sprite {
                let center = sprite.local_center();
                let half_size = sprite.visible_size().abs() * 0.5;
                if let Some(bounds) = LocalBounds2D::new(center - half_size, center + half_size)
                    && let Some(painter) = sprite_painter_order(world, entity, sprite, affine)
                    && let Some(mut entry) =
                        PickEntry2D::new(id, bounds, affine, PickOrder2D::default())
                {
                    entry.alpha_mask =
                        sprite_alpha_mask(world, sprite, &self.image_alpha_by_handle);
                    entry.clip_masks = if tilemap.is_some() {
                        clip_masks.clone()
                    } else {
                        std::mem::take(&mut clip_masks)
                    };
                    entry.locked = locked;
                    let entry_hierarchy = if tilemap.is_some() {
                        hierarchy.clone()
                    } else {
                        std::mem::take(&mut hierarchy)
                    };
                    staged.push(StagedPick2D {
                        painter,
                        hierarchy: entry_hierarchy,
                        entity_index: entity.index_u32(),
                        id,
                        entry,
                    });
                }
            }

            if let Some((map, tilemap)) = tilemap {
                let min = Vec2::new(map.origin_x as f32, map.origin_y as f32) * map.tile_size;
                let max = min + Vec2::new(map.width as f32, map.height as f32) * map.tile_size;
                if let Some(bounds) = LocalBounds2D::new(min, max)
                    && let Some(painter) = painter_order(
                        world,
                        entity,
                        affine,
                        tilemap.layer.index,
                        tilemap.sort_key,
                        None,
                    )
                    && let Some(mut entry) =
                        PickEntry2D::new(id, bounds, affine, PickOrder2D::default())
                {
                    let cells = world.get::<CachedTileCells>(entity).map_or_else(
                        || Arc::from(map.cells.0.as_slice()),
                        |cached| Arc::clone(&cached.0),
                    );
                    entry.tile_grid = Some(PickTileGrid2D {
                        tile_size: map.tile_size,
                        origin_x: map.origin_x,
                        origin_y: map.origin_y,
                        width: map.width,
                        height: map.height,
                        cells,
                    });
                    entry.clip_masks = clip_masks;
                    entry.locked = locked;
                    staged.push(StagedPick2D {
                        painter,
                        hierarchy,
                        entity_index: entity.index_u32(),
                        id,
                        entry,
                    });
                }
            }
        }
        staged.sort_unstable_by(|left, right| {
            left.painter
                .compare(&right.painter)
                .then_with(|| left.hierarchy.cmp(&right.hierarchy))
                .then_with(|| left.entity_index.cmp(&right.entity_index))
                .then_with(|| left.id.cmp(&right.id))
        });
        output.clear();
        output.reserve(staged.len());
        for (index, item) in staged.into_iter().enumerate() {
            let mut entry = item.entry;
            entry.order = PickOrder2D {
                layer: item.painter.layer,
                z: item.painter.z,
                sort_key: item.painter.sort_key,
                sort_y: item.painter.sort_y,
                tie_break: index as u64,
            };
            output.push(entry);
        }
    }

    pub(crate) fn selection_quad(&self, entity: EntityUuid) -> Option<PickCandidate2D> {
        let id = *self.entities.get(&entity)?;
        sprite_quad(self.world(), id).or_else(|| tile_quad(self.world(), id))
    }

    pub fn scene_bounds(&self, selection: &[EntityUuid]) -> Option<[Vec2; 2]> {
        let world = self.runtime.world();
        let mut corners = self
            .entities
            .iter()
            .filter(|(id, _)| selection.is_empty() || selection.contains(id))
            .filter_map(|(_, &entity)| {
                sprite_quad(world, entity).or_else(|| tile_quad(world, entity))
            })
            .flat_map(|quad| quad.world_corners().map(|corner| corner.0));
        let first = corners.next()?;
        Some(corners.fold([first, first], |[min, max], corner| {
            [min.min(corner), max.max(corner)]
        }))
    }

    pub fn tile_source(&self, entity: EntityUuid) -> Option<&TilemapSource> {
        self.world()
            .get::<TilemapSource>(*self.entities.get(&entity)?)
    }

    pub fn world_affine(&self, entity: EntityUuid) -> Option<Affine2> {
        self.runtime
            .world()
            .get::<GlobalTransform>(*self.entities.get(&entity)?)
            .and_then(projected_affine)
    }

    pub(crate) fn append_colliders(&self, frame: &mut OverlayFrame, stroke: OverlayStroke) {
        let world = self.runtime.world();
        for &entity in self.entities.values() {
            if let Some(geometry) =
                world.get::<nara_scene::components::ColliderGeometrySource>(entity)
            {
                if let Some(local) = world.get::<Transform>(entity)
                    && let Some(affine) = visible_affine(world, entity)
                    && let Some(angle) =
                        nara_physics::parented_collider_rotation_2d(affine, local.scale.truncate())
                    && let Ok((mut points, closed)) = geometry.shape.outline(local.scale.truncate())
                {
                    let pose = Affine2::from_angle_translation(angle, affine.translation);
                    if closed {
                        points.push(points[0]);
                    }
                    for edge in points.windows(2) {
                        frame.primitives.push(OverlayPrimitive::Line {
                            from: pose.transform_point2(edge[0]),
                            to: pose.transform_point2(edge[1]),
                            stroke,
                        });
                    }
                }
                continue;
            }
            if let (Some(collider), Some(local), Some(affine)) = (
                world.get::<ColliderSource>(entity),
                world.get::<Transform>(entity),
                visible_affine(world, entity),
            ) && let Ok(shape) = nara_physics2d::resolve_authored_collider(collider, local)
            {
                append_collider(
                    &mut frame.primitives,
                    shape,
                    affine,
                    local.scale.truncate(),
                    stroke,
                );
            }
        }
    }

    pub(crate) fn append_light_occluder(&self, id: EntityUuid, frame: &mut OverlayFrame) {
        use nara_render_2d::lighting::ExtractedLightOccluder2d;
        use nara_render_data::LightOccluderOptions2d;

        let world = self.world();
        let Some(&entity) = self.entities.get(&id) else {
            return;
        };
        if world.get::<LightOccluderOptions2d>(entity).is_none() {
            return;
        }
        let Some(contour) = ExtractedLightOccluder2d::for_entity(world, entity) else {
            return;
        };
        let mut vertices = contour.vertices();
        let first = vertices
            .next()
            .expect("captured shadow contour is nonempty");
        let mut from = first;
        let stroke = OverlayStroke::new(Color::rgba(0.9, 0.5, 0.95, 0.85), 1.5);
        for to in vertices.chain(std::iter::once(first)) {
            frame
                .primitives
                .push(OverlayPrimitive::Line { from, to, stroke });
            from = to;
        }
    }
}

pub fn is_3d(entity: &SceneEntity) -> bool {
    entity
        .typed::<CameraSource>()
        .ok()
        .flatten()
        .is_some_and(|c| c.pipeline == CameraKind::Pbr3d)
        || entity.components.iter().any(|(key, component)| {
            if key.as_str() == "nara.VirtualCamera" {
                return component
                    .value()
                    .and_then(|value| value.get("kind"))
                    .and_then(|kind| kind.get("Pbr3d"))
                    .is_some();
            }
            let Some(name) = key.as_str().strip_prefix("nara.") else {
                return false;
            };
            name.strip_suffix("Source").unwrap_or(name).ends_with("3d")
                || matches!(
                    name,
                    "DirectionalLight"
                        | "PointLight"
                        | "SpotLight"
                        | "AmbientLight"
                        | "ProceduralSky"
                        | "SkyboxSource"
                        | "NotShadowCaster"
                        | "NotShadowReceiver"
                )
        })
}

/// Compact geometry shared by picking, selection framing and the shaded preview.
#[derive(Clone, Copy)]
pub struct SpatialMarker {
    pub(super) bounds: Aabb3d,
    pub(super) collider: Option<ColliderOverlay3d>,
    light: Option<LightOverlay3d>,
    pub(super) sprite: bool,
    pub(super) camera: bool,
    pub(super) empty: bool,
    suggests_3d_view: bool,
}

impl SpatialMarker {
    pub const fn is_camera(&self) -> bool {
        self.camera
    }
    pub const fn is_empty(&self) -> bool {
        self.empty
    }

    pub const fn bounds(&self) -> Aabb3d {
        self.bounds
    }

    pub const fn collider(&self) -> Option<ColliderOverlay3d> {
        self.collider
    }

    fn read(
        entity: &SceneEntity,
        suggests_3d_view: bool,
        directional: Option<DirectionalLight>,
        spot: Option<SpotLight>,
        point: Option<PointLight>,
    ) -> Result<Self, PreviewError> {
        let camera =
            typed::<CameraSource>(entity)?.is_some_and(|c| c.pipeline == CameraKind::Pbr3d);
        let light = if let Some(light) = directional {
            Some(LightOverlay3d::Directional {
                position: Vec3::ZERO,
                direction: Vec3::NEG_Z,
                length: 1.,
                color: light.color,
            })
        } else if let Some(light) = spot {
            Some(LightOverlay3d::Spot {
                position: Vec3::ZERO,
                direction: Vec3::NEG_Z,
                range: light.range,
                inner_angle: light.inner_angle,
                outer_angle: light.outer_angle,
                color: light.color,
            })
        } else {
            point.map(|light| LightOverlay3d::Point {
                position: Vec3::ZERO,
                range: light.range,
                color: light.color,
            })
        };
        let mut half = Vec3::splat(if light.is_some() { 0.28 } else { 0.5 });
        let source = typed::<Collider3dSource>(entity)?;
        if let Some(c) = &source {
            let measured = match c.shape.as_str() {
                "trimesh" | "convex_hull" => Some(Aabb3d::from_points(c.vertices.iter().copied())),
                "heightfield" => {
                    let scale = c.heightfield_scale;
                    Some(Aabb3d::from_points(c.heights.0.iter().flat_map(|height| {
                        [-0.5, 0.5].map(|edge| Vec3::new(edge, *height, edge) * scale)
                    })))
                }
                _ => None,
            };
            if let Some(bounds) = measured {
                return Ok(Self {
                    bounds: bounds.filter(|_| c.validate().is_ok()).unwrap_or_else(|| {
                        Aabb3d::from_center_half_extents(Vec3::ZERO, Vec3::splat(0.5))
                            .expect("unit bounds")
                    }),
                    collider: None,
                    sprite: false,
                    camera,
                    empty: false,
                    suggests_3d_view,
                    light,
                });
            }
        }
        let collider = source.map(|c| {
            let radius = c.radius;
            let half_height = c.half_height;
            match c.shape.as_str() {
                // Product-backed shapes have no authored dimensions. Use the same
                // unit proxy for drawing, picking and framing until geometry is available.
                "mesh_bounds" | "mesh_trimesh" | "convex_hull_set" => {
                    half = Vec3::splat(0.5);
                    ColliderOverlay3d::Box { half_extents: half }
                }
                "sphere" => {
                    half = Vec3::splat(radius);
                    ColliderOverlay3d::Sphere { radius }
                }
                "capsule_y" => {
                    half = Vec3::new(radius, half_height + radius, radius);
                    ColliderOverlay3d::Capsule {
                        half_height,
                        radius,
                    }
                }
                "cylinder_y" => {
                    half = Vec3::new(radius, half_height, radius);
                    ColliderOverlay3d::Cylinder {
                        half_height,
                        radius,
                    }
                }
                _ => {
                    half = c.half_extents;
                    ColliderOverlay3d::Box { half_extents: half }
                }
            }
        });
        let bounds = Aabb3d::from_center_half_extents(Vec3::ZERO, half)
            .ok_or(PreviewError::InvalidExtent)?;
        Ok(Self {
            bounds,
            collider,
            sprite: false,
            camera,
            empty: !suggests_3d_view,
            suggests_3d_view,
            light,
        })
    }

    pub(super) fn light(self, world: Affine3A, selected: bool) -> Option<LightOverlay3d> {
        let mut light = self.light?;
        let center = world.translation.into();
        let forward = world.transform_vector3(Vec3::NEG_Z);
        match &mut light {
            LightOverlay3d::Directional {
                position,
                direction,
                ..
            } => {
                *position = center;
                *direction = forward;
            }
            LightOverlay3d::Spot {
                position,
                direction,
                range,
                ..
            } => {
                *position = center;
                *direction = forward;
                if !selected {
                    *range = range.min(1.0);
                }
            }
            LightOverlay3d::Point {
                position, range, ..
            } => {
                *position = center;
                if !selected {
                    *range = range.min(0.28);
                }
            }
        }
        Some(light)
    }
}

struct SceneRow {
    id: EntityUuid,
    name: String,
    parent: Option<EntityUuid>,
    transform: Option<Transform>,
    render_order_2d: Option<RenderOrder2d>,
    origin_exempt: Option<OriginExempt>,
    model: Option<ModelScene3dSource>,
    mesh_3d: Option<Mesh3d>,
    material_3d: Option<StandardMaterial>,
    camera_3d: Option<Camera>,
    camera_owned: bool,
    gtao: Option<nara_render_data_3d::GtaoSettings>,
    directional: Option<DirectionalLight>,
    point: Option<PointLight>,
    spot: Option<SpotLight>,
    ambient: Option<AmbientLight>,
    sky: Option<SkyboxSource>,
    gradient: Option<nara_render_3d::ProceduralSky>,
    not_shadow_caster: Option<NotShadowCaster>,
    not_shadow_receiver: Option<NotShadowReceiver>,
    render_layers: Option<RenderLayers>,
    bounds: Option<SpatialMarker>,
    proxy: Option<(shaded::Proxy, nara_render_3d::Mesh3d)>,
    authored_visibility: Visibility,
    visibility: Visibility,
    map: Option<TilemapSource>,
    orientations: Option<nara_scene::components::TileOrientations>,
    tileset: Option<(Handle<TileSet>, Arc<[TileDefinition]>)>,
    sprite_3d: Option<Sprite3dSource>,
    sprite_animator: Option<SpriteAnimatorSource>,
    sprite: Option<SpriteSource>,
    collider: Option<ColliderSource>,
    geometry: Option<nara_scene::components::ColliderGeometrySource>,
    clip_mask: Option<ClipMask2d>,
    canvas_group: Option<CanvasGroup2d>,
    lighting_2d: Lighting2dRow,
}

impl SceneRow {
    fn read(entity: &SceneEntity) -> Result<Self, PreviewError> {
        let visibility = typed::<Visibility>(entity)?.unwrap_or_default();
        let transform = typed::<Transform>(entity)?;
        let suggests_3d_view = is_3d(entity);
        let sprite = typed::<SpriteSource>(entity)?;
        let map = typed::<TilemapSource>(entity)?;
        let planar_draw = sprite.is_some()
            || map.is_some()
            || entity.components.keys().any(|id| {
                matches!(
                    id.as_str(),
                    "nara.Mesh2dSource" | "nara.Text2d" | "nara.MultiMesh2d"
                )
            });
        let render_layers = typed(entity)?;
        let camera = typed::<CameraSource>(entity)?;
        let directional = typed(entity)?;
        let spot = typed(entity)?;
        let point = typed(entity)?;
        Ok(Self {
            id: entity.id,
            name: entity.name.clone(),
            parent: entity.parent,
            model: typed(entity)?,
            sprite_3d: typed(entity)?,
            sprite_animator: typed(entity)?,
            mesh_3d: typed(entity)?,
            material_3d: typed(entity)?,
            camera_owned: camera.is_some(),
            gtao: typed(entity)?,
            camera_3d: camera
                .filter(|c| c.pipeline == CameraKind::Pbr3d)
                .map(|source| {
                    Camera::from_source(&source, render_layers)
                        .map_err(|_| PreviewError::InvalidCamera)
                })
                .transpose()?,
            directional,
            point,
            spot,
            ambient: typed(entity)?,
            sky: typed(entity)?,
            gradient: typed(entity)?,
            not_shadow_caster: typed(entity)?,
            not_shadow_receiver: typed(entity)?,
            render_layers,
            render_order_2d: typed(entity)?,
            origin_exempt: typed(entity)?,
            proxy: None,
            bounds: (suggests_3d_view || (transform.is_some() && !planar_draw))
                .then(|| SpatialMarker::read(entity, suggests_3d_view, directional, spot, point))
                .transpose()?,
            transform,
            authored_visibility: visibility,
            visibility,
            map,
            orientations: typed(entity)?,
            tileset: None,
            sprite,
            collider: typed::<ColliderSource>(entity)?,
            geometry: typed(entity)?,
            clip_mask: typed(entity)?,
            canvas_group: typed(entity)?,
            lighting_2d: Lighting2dRow::read(entity)?,
        })
    }

    fn preview_transform(&self) -> Option<Transform> {
        self.transform.or_else(|| {
            (self.sprite_3d.is_some()
                || self.model.is_some()
                || self.camera_3d.is_some()
                || self.lighting_2d.camera.is_some()
                || self.collider.is_some())
            .then_some(Transform::IDENTITY)
        })
    }

    fn renderer_sprite(
        &self,
        images: &HashMap<AssetId, PreviewImage>,
        server: Option<&AssetServer>,
    ) -> Option<Sprite> {
        let source = self.sprite.as_ref()?;
        let resolve_image = |key: AssetProductRef| {
            if key.is_primary() {
                images.get(&key.source_id()).map(|image| image.handle)
            } else {
                server.and_then(|server| server.get_product_handle::<ImageAsset>(key))
            }
        };
        let image = source.image.and_then(resolve_image);
        let normal_map = source.normal_map.and_then(resolve_image);
        let scale_mode = source.slice.map_or(SpriteScaleMode::Stretch, |slice| {
            SpriteScaleMode::Sliced(NineSlice::new(slice.x, slice.y, slice.z, slice.w))
        });
        let alpha_mode = if source.additive {
            AlphaMode::Blend(BlendMode::Additive)
        } else {
            AlphaMode::Blend(BlendMode::Straight)
        };
        let mut sprite = image
            .map_or_else(
                || Sprite::from_color(source.size, source.tint()),
                |image| Sprite::from_image(image, source.size).with_tint(source.tint()),
            )
            .with_layer(source.layer)
            .with_flip(source.flip_x, source.flip_y)
            .with_scale_mode(scale_mode)
            .with_alpha_mode(alpha_mode)
            .with_normal_scale(source.normal_scale);
        sprite.apply_source_layout(source);
        if let Some(normal_map) = normal_map {
            sprite = sprite.with_normal_map(normal_map);
        }
        Some(sprite)
    }
}

pub(crate) fn typed<T: Schema>(entity: &SceneEntity) -> Result<Option<T>, PreviewError> {
    entity
        .typed::<T>()
        .map_err(|source| PreviewError::Component {
            entity: entity.id,
            component: T::COMPONENT_ID,
            source,
        })
}

fn apply_rows(
    world: &mut World,
    entities: &mut HashMap<EntityUuid, Entity>,
    rows: Vec<SceneRow>,
    images: &HashMap<AssetId, PreviewImage>,
    materials: &HashMap<AssetId, ShaderMaterial2d>,
    removed: &[EntityUuid],
    shaded: &mut ShadedScene,
) {
    for row in &rows {
        entities.entry(row.id).or_insert_with(|| {
            world
                .spawn((
                    PreviewEntity {
                        id: row.id,
                        authored_visibility: row.authored_visibility,
                    },
                    GlobalTransform::IDENTITY,
                    row.visibility,
                ))
                .id()
        });
    }

    for row in &rows {
        let mut entity = world.entity_mut(entities[&row.id]);
        let parent = row.parent.and_then(|id| entities.get(&id).copied());
        if entity.get::<ChildOf>().map(ChildOf::parent) != parent {
            entity.remove::<ChildOf>();
        }
    }
    for id in removed {
        shaded.remove(id);
        if let Some(entity) = entities.remove(id)
            && let Ok(entity) = world.get_entity_mut(entity)
        {
            entity.despawn();
        }
    }
    for mut row in rows {
        let id = entities[&row.id];
        shaded.apply(world, id, &mut row, images);
        let sprite = row.renderer_sprite(images, world.get_resource::<AssetServer>());
        let transform = row.preview_transform();
        let mut entity = world.entity_mut(id);
        set_optional(&mut entity, row.render_order_2d);
        set_optional(&mut entity, row.origin_exempt);
        if entity
            .get::<PreviewEntity>()
            .is_some_and(|preview| preview.authored_visibility != row.authored_visibility)
        {
            entity.insert(PreviewEntity {
                id: row.id,
                authored_visibility: row.authored_visibility,
            });
        }
        if entity.get::<Visibility>() != Some(&row.visibility) {
            entity.insert(row.visibility);
        }
        set_optional(&mut entity, sprite);
        let material = row.sprite.as_ref().and_then(|sprite| sprite.material);
        set_optional(
            &mut entity,
            material.and_then(|id| materials.get(&id)).cloned(),
        );
        set_optional(&mut entity, row.collider);
        set_optional(&mut entity, row.geometry);
        set_optional(&mut entity, row.clip_mask);
        set_optional(&mut entity, row.canvas_group);
        if let (Some(source), Some((handle, definitions))) = (&row.map, row.tileset) {
            sync_tiles(
                &mut entity,
                source,
                row.orientations.as_ref(),
                handle,
                &definitions,
            );
            let reuse_cells = entity.contains::<CachedTileCells>()
                && entity
                    .get::<TilemapSource>()
                    .is_some_and(|prev| prev.cells == source.cells);
            if !reuse_cells {
                entity.insert(CachedTileCells(Arc::from(source.cells.0.as_slice())));
            }
        } else {
            entity.remove::<Tilemap>();
            entity.remove::<CachedTileCells>();
        }
        set_optional(&mut entity, row.map);
        row.lighting_2d.apply(&mut entity);
        sync_preview_transform(&mut entity, transform);
        if entity.get::<ChildOf>().is_none()
            && let Some(parent) = row.parent.and_then(|id| entities.get(&id).copied())
        {
            entity.insert(ChildOf(parent));
        }
    }
}

fn sync_tiles(
    entity: &mut EntityWorldMut<'_>,
    source: &TilemapSource,
    orientations: Option<&nara_scene::components::TileOrientations>,
    handle: Handle<TileSet>,
    definitions: &[TileDefinition],
) {
    if !entity.contains::<Tilemap>() {
        entity.insert(Tilemap::new(source.tile_size).with_tileset(handle));
    }
    let mut map = entity.get_mut::<Tilemap>().expect("inserted preview map");
    {
        map.tile_size = source.tile_size;
        map.tileset = Some(handle);
        let stale = map
            .cells()
            .filter_map(|(coord, _)| {
                let x = i64::from(coord.x) - i64::from(source.origin_x);
                let y = i64::from(coord.y) - i64::from(source.origin_y);
                (!(0..i64::from(source.width)).contains(&x)
                    || !(0..i64::from(source.height)).contains(&y))
                .then_some(coord)
            })
            .collect::<Vec<_>>();
        for coord in stale {
            map.remove_cell(coord);
        }
    }
    map.layer = TileLayer::new(source.layer);
    map.set_tile_definitions(definitions);
    let grid = source.grid(orientations);
    for (index, &value) in grid.ids().iter().enumerate() {
        let Some((x, y)) = source.cell_coordinates(index) else {
            continue;
        };
        let coord = TileCoord::new(x, y);
        let cell = value.checked_sub(1).map(|tile| {
            TileCell::from_authored(TileIndex::new(u32::from(tile)), grid.orientation(index))
        });
        if map.get_cell(coord) != cell.as_ref() {
            if let Some(cell) = cell {
                map.set_cell(coord, cell);
            } else {
                map.remove_cell(coord);
            }
        }
    }
}

fn sync_preview_transform(entity: &mut EntityWorldMut<'_>, value: Option<Transform>) {
    let value = value.or_else(|| {
        let world = entity.world();
        let transform_id = world.component_id::<Transform>()?;
        entity
            .archetype()
            .components()
            .iter()
            .any(|&id| {
                world
                    .get_required_components_by_id(id)
                    .is_some_and(|required| required.iter_ids().any(|id| id == transform_id))
            })
            .then_some(Transform::IDENTITY)
    });
    set_optional(entity, value);
}

fn set_optional<T: Component + PartialEq>(entity: &mut EntityWorldMut<'_>, value: Option<T>) {
    if entity.get::<T>() != value.as_ref() {
        if let Some(value) = value {
            entity.insert(value);
        } else {
            entity.remove::<T>();
        }
    }
}

fn camera_geometry(
    camera: ViewportCamera2D,
    extent: Extent2d,
) -> Result<(Transform, ViewportRect, f32), PreviewError> {
    let viewport = ViewportRect::from_extent(extent).ok_or(PreviewError::InvalidExtent)?;
    let logical = camera.panel_size().as_vec2().as_dvec2();
    let aspect_adjustment =
        (logical.x * f64::from(extent.height)) / (logical.y * f64::from(extent.width));
    let viewport_height = (logical.y / f64::from(camera.zoom())) as f32;
    let transform = Transform {
        translation: camera.center().0.extend(0.0),
        scale: Vec3::new(aspect_adjustment as f32, 1.0, 1.0),
        ..Transform::IDENTITY
    };
    let affine = projected_affine(&GlobalTransform::from_transform(transform))
        .ok_or(PreviewError::InvalidCamera)?;
    ViewMapping2d::orthographic(affine.into(), viewport_height, viewport)
        .ok_or(PreviewError::InvalidCamera)?;
    Ok((transform, viewport, viewport_height))
}

fn visible_affine(world: &World, entity: Entity) -> Option<Affine2> {
    if !world.get::<InheritedVisibility>(entity)?.get() {
        return None;
    }
    projected_affine(world.get::<GlobalTransform>(entity)?)
}

fn projected_affine(global: &GlobalTransform) -> Option<Affine2> {
    let (origin, x_axis, y_axis, _) = global.affine_2d_axes();
    let affine = Affine2::from_cols(x_axis, y_axis, origin);
    affine.is_finite().then_some(affine)
}

fn presentation_affine(world: &World, entity: Entity) -> Option<Affine3A> {
    let global = world.get::<GlobalTransform>(entity)?;
    Some(
        world
            .get_resource::<nara_render_data::CameraPresentationPoses>()
            .map_or_else(|| global.affine(), |poses| poses.resolve(entity, global)),
    )
}

fn tile_quad(world: &World, entity: Entity) -> Option<PickCandidate2D> {
    let map = world.get::<TilemapSource>(entity)?;
    let id = world.get::<PreviewEntity>(entity)?.id;
    let min = Vec2::new(map.origin_x as f32, map.origin_y as f32) * map.tile_size;
    let max = min + Vec2::new(map.width as f32, map.height as f32) * map.tile_size;
    PickCandidate2D::new(
        id,
        LocalBounds2D::new(min, max)?,
        visible_affine(world, entity)?,
    )
}

fn sprite_quad(world: &World, entity: Entity) -> Option<PickCandidate2D> {
    let id = world.get::<PreviewEntity>(entity)?.id;
    let sprite = world.get::<Sprite>(entity)?;
    let center = sprite.local_center();
    let half_size = sprite.visible_size().abs() * 0.5;
    let bounds = LocalBounds2D::new(center - half_size, center + half_size)?;
    PickCandidate2D::new(id, bounds, visible_affine(world, entity)?)
}

fn rgba8_alpha_pixels(image: &ImageAsset) -> Option<AlphaPixels> {
    if image.format() != ImageFormat::Rgba8 {
        return None;
    }
    let extent = image.extent();
    if extent.width == 0 || extent.height == 0 {
        return None;
    }
    if let Some(pixels) = image.try_resident_base_pixels() {
        return Some((extent.width, extent.height, Arc::from(pixels)));
    }
    let base = image.materialize_base_rgba8().ok()?;
    let pixels = base.try_resident_base_pixels()?;
    Some((extent.width, extent.height, Arc::from(pixels)))
}

fn sprite_painter_order<'a>(
    world: &'a World,
    mut entity: Entity,
    mut sprite: &'a Sprite,
    affine: Affine2,
) -> Option<PainterOrder> {
    let mut painter = painter_order(
        world,
        entity,
        affine,
        sprite.layer,
        sprite.sort_key,
        sprite.y_sort_anchor,
    )?;
    for _ in 0..world.entities().len() {
        let order = render_order_2d(world, entity);
        if !sprite.inherit_sort
            || sprite.layer != 0
            || order.layer != 0
            || order.sort_group.is_some()
            || order.y_sort_offset.is_some()
            || sprite.y_sort_anchor.is_some()
        {
            break;
        }
        let Some(parent) = world.get::<ChildOf>(entity).map(ChildOf::parent) else {
            break;
        };
        let Some(parent_sprite) = world.get::<Sprite>(parent) else {
            break;
        };
        let Some(affine) = world
            .get::<GlobalTransform>(parent)
            .and_then(projected_affine)
        else {
            break;
        };
        let Some(order) = painter_order(
            world,
            parent,
            affine,
            parent_sprite.layer,
            parent_sprite.sort_key,
            parent_sprite.y_sort_anchor,
        ) else {
            break;
        };
        if sprite.sort_key != 0 && sprite.sort_key != order.sort_key {
            break;
        }
        painter.layer = order.layer;
        painter.sort_key = order.sort_key;
        painter.sort_y = order.sort_y;
        entity = parent;
        sprite = parent_sprite;
    }
    Some(painter)
}

fn render_order_2d(world: &World, entity: Entity) -> GlobalRenderOrder2d {
    world
        .get::<RenderOrder2d>(entity)
        .and_then(|_| world.get::<GlobalRenderOrder2d>(entity).copied())
        .unwrap_or_else(|| GlobalRenderOrder2d {
            sub_order: effective_sub_order_2d(world, entity),
            ..Default::default()
        })
}

fn painter_order(
    world: &World,
    entity: Entity,
    affine: Affine2,
    layer: i32,
    sort_key: i32,
    anchor: Option<Vec2>,
) -> Option<PainterOrder> {
    let order = render_order_2d(world, entity);
    let z = order.sub_order + 0.0;
    let sort_y = order.y_sort_offset.map_or_else(
        || anchor.map_or(0.0, |anchor| affine.transform_point2(anchor).y),
        |offset| affine.translation.y + affine.matrix2.y_axis.y * offset,
    ) + 0.0;
    (z.is_finite() && sort_y.is_finite()).then_some(PainterOrder {
        layer: layer.saturating_add(order.layer),
        z,
        sort_key: order.sort_group.unwrap_or(sort_key),
        sort_y,
    })
}

fn sprite_alpha_mask(
    world: &World,
    sprite: &Sprite,
    alpha_by_handle: &HashMap<Handle<ImageAsset>, AlphaPixels>,
) -> Option<PickAlphaMask2D> {
    let TextureRef::Image(slot) = sprite.material.texture.as_ref()? else {
        return None;
    };
    let (width, height, rgba8) = match slot {
        AssetSlot::Handle(handle) => alpha_by_handle.get(handle).cloned().or_else(|| {
            world
                .get_resource::<Assets<ImageAsset>>()
                .and_then(|assets| assets.get(*handle))
                .and_then(rgba8_alpha_pixels)
        })?,
        AssetSlot::Inline(image) => rgba8_alpha_pixels(image)?,
        AssetSlot::Product(product) => world
            .get_resource::<AssetServer>()
            .and_then(|server| server.get_product_handle::<ImageAsset>(*product))
            .and_then(|handle| {
                alpha_by_handle.get(&handle).cloned().or_else(|| {
                    world
                        .get_resource::<Assets<ImageAsset>>()
                        .and_then(|assets| assets.get(handle))
                        .and_then(rgba8_alpha_pixels)
                })
            })?,
    };
    let region = sprite.texture_region.unwrap_or(TextureRegion::FULL);
    Some(PickAlphaMask2D {
        width,
        height,
        rgba8,
        uv_min: region.min,
        uv_max: region.min + region.size,
        flip_x: sprite.flip_x,
        flip_y: sprite.flip_y,
        tint_alpha: sprite.material.tint.a,
    })
}

fn entity_own_clip_masks(world: &World, entity: Entity, masks: &mut Vec<PickClipMask2D>) {
    let Some(global) = world.get::<GlobalTransform>(entity) else {
        return;
    };
    let Some(affine) = projected_affine(global) else {
        return;
    };
    if let Some(&clip) = world.get::<ClipMask2d>(entity) {
        masks.push(PickClipMask2D {
            world_from_local: affine,
            size: clip.size,
            corner_radius: clip.corner_radius,
            inverted: clip.inverted,
        });
    }
    if let Some(size) = world
        .get::<CanvasGroup2d>(entity)
        .and_then(|group| group.clip_rect)
    {
        masks.push(PickClipMask2D {
            world_from_local: affine,
            size,
            corner_radius: 0.0,
            inverted: false,
        });
    }
}

#[derive(Default)]
struct ClipMaskMemo {
    cache: HashMap<Entity, Vec<PickClipMask2D>>,
    chain: Vec<Entity>,
    visiting: HashSet<Entity>,
}

impl ClipMaskMemo {
    fn resolve(&mut self, world: &World, entity: Entity, max_depth: usize) -> Vec<PickClipMask2D> {
        if let Some(cached) = self.cache.get(&entity) {
            return cached.clone();
        }
        self.chain.clear();
        self.visiting.clear();
        let mut cursor = Some(entity);
        let mut hit_cycle = false;
        let mut base = None;
        while let Some(current) = cursor {
            if self.cache.contains_key(&current) {
                base = Some(current);
                break;
            }
            if !self.visiting.insert(current) || self.chain.len() > max_depth {
                hit_cycle = true;
                break;
            }
            self.chain.push(current);
            cursor = world.get::<ChildOf>(current).map(ChildOf::parent);
        }
        if hit_cycle {
            return collect_clip_masks(world, entity, max_depth);
        }
        let mut parent_masks = base
            .and_then(|id| self.cache.get(&id))
            .cloned()
            .unwrap_or_default();
        for current in self.chain.drain(..).rev() {
            let mut masks = Vec::new();
            entity_own_clip_masks(world, current, &mut masks);
            masks.extend_from_slice(&parent_masks);
            self.cache.insert(current, masks.clone());
            parent_masks = masks;
        }
        parent_masks
    }
}

fn collect_clip_masks(world: &World, entity: Entity, max_depth: usize) -> Vec<PickClipMask2D> {
    let mut masks = Vec::new();
    let mut cursor = Some(entity);
    let mut depth = 0;
    while let Some(current) = cursor {
        entity_own_clip_masks(world, current, &mut masks);
        depth += 1;
        if depth > max_depth {
            break;
        }
        cursor = world.get::<ChildOf>(current).map(ChildOf::parent);
    }
    masks
}

fn append_collider(
    output: &mut Vec<OverlayPrimitive>,
    shape: nara_physics2d::Collider2d,
    affine: Affine2,
    local_scale: Vec2,
    stroke: OverlayStroke,
) {
    use nara_physics2d::Collider2d;

    match shape {
        Collider2d::Circle { radius } => {
            output.push(OverlayPrimitive::Circle {
                center: affine.translation,
                radius,
                stroke,
            });
        }
        Collider2d::Box { half_extents: half } => {
            let Some(rotation) = nara_physics::parented_collider_rotation_2d(affine, local_scale)
            else {
                return;
            };
            let pose = Affine2::from_angle_translation(rotation, affine.translation);
            output.push(OverlayPrimitive::Rect {
                corners: [
                    -half,
                    Vec2::new(half.x, -half.y),
                    half,
                    Vec2::new(-half.x, half.y),
                ]
                .map(|point| pose.transform_point2(point)),
                stroke,
            });
        }
        _ => {}
    }
}
