use super::super::assets::{PreparedModel, Surfaces};
use super::*;
use nara_asset::{
    Asset, AssetBatch, AssetServer, AssetSlot, TextureRef,
    model::{ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind},
};
use nara_editor_core::{
    viewport::{
        Preview3dCameraStatus, Preview3dLiveObservations, Preview3dMissingProduct,
        Preview3dProxyEntry, Preview3dViewMode,
    },
    viewport3d::ViewportProjection3D,
};
use nara_geometry_gen as geometry;
use nara_render_3d::{
    GtaoSettings, Mesh3d, MsaaSamples, NotShadowCaster, NotShadowReceiver, Outline3d,
    OutlineSettings3d, ProceduralSky, RenderLayers, RenderQualityTier, ShadowConfig3d, Skybox,
    StandardMaterial,
};
use nara_scene::spatial::MorphWeights3d;
use std::sync::Arc;

const ORANGE: Color = Color::rgb(1.0, 0.58, 0.12);
const STUDIO_CLEAR_COLOR: Color = Color::rgb(0.032, 0.042, 0.058);

#[derive(Clone)]
struct AuthoredCamera3d {
    name: String,
    source: Camera,
}

#[derive(Clone)]
struct ModelEmbeddedCamera {
    entity: Entity,
    node_id: EntityUuid,
    name: String,
    enabled: bool,
    projection: CameraProjection,
    aspect_ratio: Option<f32>,
}

struct AuthoredSky {
    camera_owned: bool,
    components: (Option<Skybox>, Option<ProceduralSky>),
}

struct ResolvedGameCamera {
    entity: Entity,
    camera: Camera,
    sky_owner: Option<EntityUuid>,
}

struct SpawnInstanceOptions {
    material: Option<AssetProductRef>,
    enable_cameras: bool,
    enable_shadows: bool,
    layers: Option<RenderLayers>,
    not_shadow_caster: bool,
    not_shadow_receiver: bool,
}

pub(super) struct ShadedScene {
    pub camera: Entity,
    pub markers: BTreeMap<EntityUuid, SpatialMarker>,
    pub(super) studio: Entity,
    view_mode: Preview3dViewMode,
    quality_tier: RenderQualityTier,
    studio_fill_active: bool,
    last_game_camera: Option<Entity>,
    names: HashMap<EntityUuid, String>,
    cameras: BTreeMap<EntityUuid, AuthoredCamera3d>,
    lights: HashSet<EntityUuid>,
    ambient: HashSet<EntityUuid>,
    skies: BTreeMap<EntityUuid, AuthoredSky>,
    models: HashMap<AssetProductRef, Arc<PreparedModel>>,
    pub selected: HashSet<EntityUuid>,
    pub missing_models: HashMap<EntityUuid, AssetProductRef>,
    missing_meshes: HashMap<EntityUuid, AssetProductRef>,
    missing_materials: HashMap<EntityUuid, AssetProductRef>,
    missing_skies: HashMap<EntityUuid, AssetProductRef>,
    proxied: BTreeMap<EntityUuid, String>,
    scratch: HashSet<EntityUuid>,
    pub(super) surfaces: Surfaces,
    flipbooks: HashMap<AssetId, SpriteAnimationSet>,
    pub(super) animated: HashMap<EntityUuid, Entity>,
    cube: Mesh3d,
    clay: StandardMaterial,
}

#[derive(Component)]
pub(super) struct Instance {
    pub(super) model: Arc<PreparedModel>,
    material: Option<AssetProductRef>,
    enable_cameras: bool,
    enable_shadows: bool,
    layers: Option<RenderLayers>,
    not_shadow_caster: bool,
    not_shadow_receiver: bool,
    roots: Vec<Entity>,
    meshes: Arc<[Entity]>,
    light_count: usize,
    cameras: Vec<ModelEmbeddedCamera>,
}

#[derive(Component, PartialEq)]
pub(super) struct Proxy(Option<ColliderOverlay3d>, Aabb3d);

impl Proxy {
    fn mesh(&self, cube: &Mesh3d) -> Result<Mesh3d, PreviewError> {
        let mesh = match self.0 {
            Some(ColliderOverlay3d::Sphere { radius }) => geometry::sphere(radius, 32, 16)?,
            Some(ColliderOverlay3d::Capsule {
                radius,
                half_height,
            }) => geometry::capsule(radius, 2.0 * half_height, 32, 8)?,
            Some(ColliderOverlay3d::Cylinder {
                radius,
                half_height,
            }) => geometry::cylinder(radius, 2.0 * half_height, 32)?,
            Some(ColliderOverlay3d::Box { half_extents }) => geometry::cuboid(2.0 * half_extents)?,
            _ if self.1.size() == Vec3::ONE && self.1.center() == Vec3::ZERO => {
                return Ok(cube.clone());
            }
            _ => {
                // Mesh and heightfield colliders may be planar or offset from the pivot.
                let bounds = geometry::cuboid(self.1.size().max(Vec3::splat(0.001)))?;
                let mut builder = geometry::MeshBuilder3d::new();
                builder.add_mesh(&bounds, Affine3A::from_translation(self.1.center()), 0)?;
                Arc::new(builder.build()?)
            }
        };
        Ok(Mesh3d::from_mesh(mesh))
    }
}

impl ShadedScene {
    pub fn new(world: &mut World, target: Handle<RenderImage2d>) -> Result<Self, PreviewError> {
        let quality_tier = RenderQualityTier::default();
        world.insert_resource(quality_tier);
        world.insert_resource(ShadowConfig3d::for_quality_tier(quality_tier));
        let camera = world
            .spawn((
                Camera {
                    enabled: false,
                    target: RenderTarget::Image(target),
                    clear_color: Some(STUDIO_CLEAR_COLOR),
                    ..Camera::pbr_3d()
                },
                Transform::IDENTITY,
                OutlineSettings3d {
                    enabled: true,
                    color: ORANGE,
                    width_px: 2.0,
                },
            ))
            .id();
        let studio = world
            .spawn(Transform::from_xyz(3.0, 6.0, 2.0).looking_at(Vec3::ZERO, Vec3::Y))
            .id();
        let mut scene = Self {
            camera,
            studio,
            view_mode: Preview3dViewMode::Studio,
            quality_tier,
            studio_fill_active: false,
            last_game_camera: None,
            names: HashMap::new(),
            cameras: BTreeMap::new(),
            markers: BTreeMap::new(),
            lights: HashSet::new(),
            ambient: HashSet::new(),
            skies: BTreeMap::new(),
            models: HashMap::new(),
            selected: HashSet::new(),
            missing_models: HashMap::new(),
            missing_meshes: HashMap::new(),
            missing_materials: HashMap::new(),
            missing_skies: HashMap::new(),
            proxied: BTreeMap::new(),
            scratch: HashSet::new(),
            surfaces: Surfaces::default(),
            flipbooks: HashMap::new(),
            animated: HashMap::new(),
            cube: Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
            clay: StandardMaterial::matte(Color::rgb(0.48, 0.53, 0.61), 0.72),
        };
        scene.update_studio(world, &HashMap::new());
        Ok(scene)
    }

    pub const fn view_mode(&self) -> Preview3dViewMode {
        self.view_mode
    }

    pub fn set_view_mode(&mut self, mode: Preview3dViewMode) {
        self.view_mode = mode;
    }

    pub const fn quality_tier(&self) -> RenderQualityTier {
        self.quality_tier
    }

    pub fn set_quality_tier(&mut self, world: &mut World, tier: RenderQualityTier) {
        self.quality_tier = tier;
        world.insert_resource(tier);
        world.insert_resource(ShadowConfig3d::for_quality_tier(tier));
    }

    pub fn models_changed(&self, assets: Option<&PreviewAssets>) -> bool {
        let Some(assets) = assets else {
            return !self.flipbooks.is_empty()
                || !self.models.is_empty()
                || !self.surfaces.materials.is_empty()
                || !self.surfaces.images.is_empty()
                || !self.surfaces.shaders.is_empty();
        };
        self.flipbooks != assets.flipbooks
            || !self.surfaces.same_content(&assets.surfaces)
            || self.models.len() != assets.models.len()
            || self.models.iter().any(|(key, old)| {
                assets
                    .models
                    .get(key)
                    .is_none_or(|model| !Arc::ptr_eq(model, old))
            })
    }

    pub fn stage_products(
        &self,
        world: &World,
        assets: Option<&PreviewAssets>,
        batch: &mut AssetBatch,
    ) -> Result<Option<AssetServer>, PreviewError> {
        if !self.models_changed(assets) {
            return Ok(None);
        }
        // Claims on this private catalogue also detect conflicting types within the new batch.
        let mut server = world.resource::<AssetServer>().clone();
        let empty = PreviewAssets::default();
        let next = assets.unwrap_or(&empty);
        for (&id, set) in &next.flipbooks {
            if self.flipbooks.get(&id) != Some(set) {
                batch.stage(
                    server.reserve_product::<SpriteAnimationSet>(AssetProductRef::primary(id))?,
                    Some(set.clone()),
                );
            }
        }
        for &id in self.flipbooks.keys() {
            if !next.flipbooks.contains_key(&id)
                && let Some(handle) =
                    server.get_product_handle::<SpriteAnimationSet>(AssetProductRef::primary(id))
            {
                batch.stage(handle, None);
            }
        }
        let changed = |key: &AssetProductRef| !self.surfaces.unchanged(&next.surfaces, key);
        stage_products(
            &mut server,
            batch,
            &self.surfaces.images,
            &next.surfaces.images,
            changed,
        )?;
        stage_products(
            &mut server,
            batch,
            &self.surfaces.shaders,
            &next.surfaces.shaders,
            changed,
        )?;
        stage_products(
            &mut server,
            batch,
            &self.surfaces.materials,
            &next.surfaces.materials,
            changed,
        )?;
        let empty = HashMap::new();
        for (key, old) in &self.models {
            if !next.models.contains_key(key) {
                stage_products(&mut server, batch, &old.meshes, &empty, |_| true)?;
            }
        }
        for (key, new) in &next.models {
            let old = self.models.get(key);
            if old.is_none_or(|old| !Arc::ptr_eq(old, new)) {
                stage_products(
                    &mut server,
                    batch,
                    old.map_or(&empty, |m| &m.meshes),
                    &new.meshes,
                    |_| true,
                )?;
            }
        }
        Ok(Some(server))
    }

    pub fn adopt_products(&mut self, assets: Option<&PreviewAssets>) {
        self.flipbooks = assets.map(|a| a.flipbooks.clone()).unwrap_or_default();
        self.models = assets.map(|a| a.models.clone()).unwrap_or_default();
        self.surfaces = assets.map(|a| a.surfaces.clone()).unwrap_or_default();
    }

    pub fn prepare_rows(
        &self,
        world: &World,
        entities: &HashMap<EntityUuid, Entity>,
        assets: Option<&PreviewAssets>,
        rows: &mut [SceneRow],
    ) -> Result<(), PreviewError> {
        for row in rows {
            let Some(marker) = row.bounds.as_mut() else {
                continue;
            };
            if let Some(sprite) = &row.sprite_3d {
                marker.sprite = true;
                let mirror = Vec2::new(
                    if sprite.flip_x { -1. } else { 1. },
                    if sprite.flip_y { -1. } else { 1. },
                );
                let center = (sprite.trim_offset * mirror
                    - sprite.pivot.clamp(Vec2::splat(-0.5), Vec2::splat(0.5)))
                    * sprite.size;
                marker.bounds = Aabb3d::from_center_half_extents(
                    center.extend(0.),
                    (sprite.size * 0.5).extend(0.),
                )
                .ok_or(PreviewError::InvalidExtent)?;
            }
            let model = row
                .model
                .as_ref()
                .and_then(|source| assets?.models.get(&source.model));
            if let Some(model) = model {
                marker.bounds = model.bounds;
                continue;
            }
            if row.model.is_none()
                && let Some(mesh_3d) = &row.mesh_3d
            {
                let resolved_mesh = match &mesh_3d.0 {
                    AssetSlot::Inline(mesh) => Some(mesh.as_ref()),
                    AssetSlot::Product(key) => assets
                        .and_then(|assets| {
                            assets
                                .models
                                .get(&AssetProductRef::primary(key.source_id()))
                        })
                        .and_then(|prepared| prepared.meshes.get(key)),
                    AssetSlot::Handle(_) => None,
                };
                if let Some(mesh) = resolved_mesh {
                    if let Some(bounds) = Aabb3d::from_points(mesh.positions().iter().copied()) {
                        marker.bounds = bounds;
                    }
                    continue;
                }
            }
            if marker.sprite {
                continue;
            }
            marker.empty |= marker.collider.is_none()
                && row.model.is_none()
                && row.mesh_3d.is_none()
                && (marker.camera
                    || marker.light.is_some()
                    || row.ambient.is_some()
                    || row.sky.is_some()
                    || row.gradient.is_some());
            if !marker.empty {
                let shape = Proxy(marker.collider, marker.bounds);
                let old = entities
                    .get(&row.id)
                    .and_then(|&entity| world.get::<Proxy>(entity));
                if old != Some(&shape) {
                    let mesh = shape.mesh(&self.cube)?;
                    row.proxy = Some((shape, mesh));
                }
            }
        }
        Ok(())
    }

    pub fn remove(&mut self, id: &EntityUuid) {
        self.markers.remove(id);
        self.animated.remove(id);
        self.names.remove(id);
        self.cameras.remove(id);
        self.missing_models.remove(id);
        self.missing_meshes.remove(id);
        self.missing_materials.remove(id);
        self.missing_skies.remove(id);
        self.proxied.remove(id);
        self.lights.remove(id);
        self.ambient.remove(id);
        self.skies.remove(id);
    }

    pub(super) fn sync_camera(&mut self, row: &SceneRow) {
        if let Some(source) = row.camera_3d {
            self.cameras.insert(
                row.id,
                AuthoredCamera3d {
                    name: row.name.clone(),
                    source,
                },
            );
        } else {
            self.cameras.remove(&row.id);
        }
    }

    fn apply_sprite(&mut self, world: &mut World, entity: Entity, row: &SceneRow) {
        let mut object = world.entity_mut(entity);
        let Some(source) = &row.sprite_3d else {
            object.remove::<(Sprite3d, SpriteAnimator, SpriteFrameState)>();
            return;
        };
        object.insert(Sprite3d::from(source));
        let binding = nara_sprite_anim::effective_flipbook_binding(
            row.sprite_animator.as_ref(),
            Some(source),
        );
        if let Some((id, clip)) = binding
            && let Some(animation) = self.flipbooks.get(&id).and_then(|set| set.get(clip))
            && let Some(handle) = object
                .world()
                .resource::<AssetServer>()
                .get_product_handle(AssetProductRef::primary(id))
        {
            self.animated.insert(row.id, entity);
            if object.get::<SpriteAnimator>().is_none_or(|a| {
                a.set() != handle
                    || a.clip() != clip
                    || (a.is_completed()
                        && animation.mode() != nara_sprite_anim::PlaybackMode::Once)
            }) {
                object.insert(SpriteAnimator::new(handle, clip));
            }
        } else {
            object.remove::<(SpriteAnimator, SpriteFrameState)>();
        }
    }

    pub fn apply(
        &mut self,
        world: &mut World,
        entity: Entity,
        row: &mut SceneRow,
        images: &HashMap<AssetId, PreviewImage>,
    ) {
        self.remove(&row.id);
        self.names.insert(row.id, row.name.clone());
        self.sync_camera(row);
        self.apply_sprite(world, entity, row);
        let mut object = world.entity_mut(entity);
        set_optional(&mut object, row.directional);
        set_optional(&mut object, row.point);
        set_optional(&mut object, row.spot);
        set_optional(&mut object, row.ambient);
        set_optional(&mut object, row.sky);
        set_optional(&mut object, row.gradient);
        set_optional(&mut object, row.not_shadow_caster);
        set_optional(&mut object, row.not_shadow_receiver);
        set_optional(&mut object, row.render_layers);
        set_optional(&mut object, row.gtao);

        let model = row
            .model
            .as_ref()
            .and_then(|source| self.models.get(&source.model));
        if model.is_none()
            && let Some(source) = &row.model
        {
            self.missing_models.insert(row.id, source.model);
        }
        let enable_cameras = row
            .model
            .as_ref()
            .is_some_and(|source| source.enable_cameras);
        let enable_shadows = row
            .model
            .as_ref()
            .is_some_and(|source| source.enable_shadows);
        let requested_material = row.model.as_ref().and_then(|source| source.material);
        let material = requested_material.filter(|key| self.surfaces.materials.contains_key(key));
        if let Some(key) = requested_material
            && material.is_none()
        {
            self.missing_materials.insert(row.id, key);
        }
        let not_shadow_caster = row.not_shadow_caster.is_some();
        let not_shadow_receiver = row.not_shadow_receiver.is_some();
        if let Some(instance) = object.get::<Instance>()
            && (model.is_none_or(|m| !Arc::ptr_eq(m, &instance.model))
                || material != instance.material
                || enable_cameras != instance.enable_cameras
                || enable_shadows != instance.enable_shadows
                || row.render_layers != instance.layers
                || not_shadow_caster != instance.not_shadow_caster
                || not_shadow_receiver != instance.not_shadow_receiver)
            && let Some(instance) = object.take::<Instance>()
        {
            for root in instance.roots {
                world.despawn(root);
            }
        }
        let mut object = world.entity_mut(entity);
        let Some(marker) = row.bounds else {
            object.remove::<(Proxy, Mesh3d, StandardMaterial, Outline3d)>();
            return;
        };
        if marker.light.is_some() {
            self.lights.insert(row.id);
        }
        if row.ambient.is_some() {
            self.ambient.insert(row.id);
        }
        if row.sky.is_some() || row.gradient.is_some() {
            if let Some(sky_source) = row.sky
                && let Some(key) = sky_source.image
            {
                let resolved = if key.is_primary() {
                    images.contains_key(&key.source_id())
                } else {
                    self.surfaces.images.contains_key(&key)
                };
                if !resolved {
                    self.missing_skies.insert(row.id, key);
                }
            }
            let sky = row.sky.map(|s| Skybox {
                color: s.color,
                image: s.image.map(|key| {
                    images
                        .get(&key.source_id())
                        .filter(|_| key.is_primary())
                        .map_or_else(
                            || TextureRef::product(key),
                            |image| TextureRef::handle(image.handle),
                        )
                }),
                procedural: s.gradient.then_some(ProceduralSky {
                    zenith: s.zenith,
                    horizon: s.horizon,
                    ground: s.ground,
                }),
            });
            self.skies.insert(
                row.id,
                AuthoredSky {
                    camera_owned: row.camera_owned,
                    components: (sky, row.gradient),
                },
            );
        }

        let standalone_mesh = if row.model.is_none() {
            row.mesh_3d.as_ref().and_then(|mesh| match &mesh.0 {
                AssetSlot::Inline(_) | AssetSlot::Handle(_) => Some(mesh.clone()),
                AssetSlot::Product(key) => {
                    let found = self
                        .models
                        .get(&AssetProductRef::primary(key.source_id()))
                        .is_some_and(|prepared| prepared.meshes.contains_key(key));
                    if found {
                        Some(mesh.clone())
                    } else {
                        self.missing_meshes.insert(row.id, *key);
                        None
                    }
                }
            })
        } else {
            None
        };

        if let Some(mesh) = standalone_mesh {
            object.remove::<Proxy>();
            let surface = match &row.material_3d {
                Some(mat) => match mat.0.product_ref() {
                    Some(key) if !self.surfaces.materials.contains_key(&key) => {
                        self.missing_materials.insert(row.id, key);
                        self.clay.clone()
                    }
                    _ => mat.clone(),
                },
                None => StandardMaterial::default(),
            };
            object.insert((mesh, surface));
        } else if let Some((shape, mesh)) = row.proxy.take() {
            object.insert((shape, mesh, self.clay.clone()));
            self.proxied
                .insert(row.id, proxy_reason(row, marker).to_owned());
        } else if model.is_some() || marker.empty || marker.sprite {
            object.remove::<(Proxy, Mesh3d, StandardMaterial)>();
        } else {
            self.proxied
                .insert(row.id, proxy_reason(row, marker).to_owned());
        }

        let selected = self.selected.contains(&row.id);
        let spawned = if let Some(model) = model
            && !object.contains::<Instance>()
        {
            let instance = Instance::spawn(
                world,
                entity,
                model,
                SpawnInstanceOptions {
                    material,
                    enable_cameras,
                    enable_shadows,
                    layers: row.render_layers,
                    not_shadow_caster,
                    not_shadow_receiver,
                },
                &self.clay,
            );
            world.entity_mut(entity).insert(instance);
            true
        } else {
            false
        };
        self.markers.insert(row.id, marker);
        if (spawned && selected) || world.get::<Outline3d>(entity).is_some() != selected {
            outline(world, entity, selected);
        }
    }

    fn visible_light_counts(
        &self,
        world: &World,
        entities: &HashMap<EntityUuid, Entity>,
    ) -> (usize, usize) {
        let visible = |id: &EntityUuid| {
            entities
                .get(id)
                .and_then(|&entity| world.get::<InheritedVisibility>(entity))
                .copied()
                .is_some_and(InheritedVisibility::get)
        };
        let scene_lights = self.lights.iter().filter(|id| visible(id)).count();
        let mut model_lights = 0usize;
        for id in self.markers.keys() {
            if !visible(id) {
                continue;
            }
            if let Some(&entity) = entities.get(id)
                && let Some(instance) = world.get::<Instance>(entity)
            {
                model_lights += instance.light_count;
            }
        }
        (scene_lights, model_lights)
    }

    fn resolve_active_game_camera(
        &self,
        world: &World,
        entities: &HashMap<EntityUuid, Entity>,
    ) -> (
        Preview3dCameraStatus,
        Option<ResolvedGameCamera>,
        usize,
        usize,
    ) {
        let visible = |id: &EntityUuid| {
            entities
                .get(id)
                .and_then(|&entity| world.get::<InheritedVisibility>(entity))
                .copied()
                .is_some_and(InheritedVisibility::get)
        };

        let authored_cam_count = self.cameras.len();
        let mut best_authored: Option<(i32, EntityUuid, &AuthoredCamera3d)> = None;
        for (&id, cam) in &self.cameras {
            if !cam.source.enabled || !visible(&id) {
                continue;
            }
            if best_authored
                .as_ref()
                .is_none_or(|best| (cam.source.order, id) < (best.0, best.1))
            {
                best_authored = Some((cam.source.order, id, cam));
            }
        }

        let mut model_cam_count = 0usize;
        let mut disabled_model_cams = 0usize;
        let mut best_model: Option<(EntityUuid, &ModelEmbeddedCamera, Option<RenderLayers>)> = None;
        for &owner_id in self.markers.keys() {
            let Some(&ecs_entity) = entities.get(&owner_id) else {
                continue;
            };
            let Some(instance) = world.get::<Instance>(ecs_entity) else {
                continue;
            };
            let owner_visible = visible(&owner_id);
            for cam in &instance.cameras {
                if cam.enabled {
                    model_cam_count += 1;
                    if owner_visible
                        && best_model.is_none()
                        && world
                            .get::<InheritedVisibility>(cam.entity)
                            .is_some_and(|v| v.get())
                    {
                        best_model = Some((owner_id, cam, instance.layers));
                    }
                } else {
                    disabled_model_cams += 1;
                }
            }
        }

        let total_cameras = authored_cam_count + model_cam_count;

        if let Some((order, id, cam)) = best_authored
            && (order <= 0 || best_model.is_none())
            && let Some(&ecs_entity) = entities.get(&id)
        {
            return (
                Preview3dCameraStatus::AuthoredEntity {
                    entity: id,
                    name: cam.name.clone(),
                    order,
                },
                Some(ResolvedGameCamera {
                    entity: ecs_entity,
                    camera: cam.source,
                    sky_owner: Some(id),
                }),
                total_cameras,
                model_cam_count,
            );
        }

        if let Some((owner_id, cam, layers)) = best_model {
            return (
                Preview3dCameraStatus::ModelEmbedded {
                    entity: owner_id,
                    model_node: cam.node_id,
                    name: cam.name.clone(),
                },
                Some(ResolvedGameCamera {
                    entity: cam.entity,
                    camera: Camera {
                        projection: cam.projection,
                        render_layers: layers.unwrap_or_default(),
                        pipeline: nara_render_data::CameraPipeline::Pbr3d(
                            nara_render_data::Pbr3dCameraConfig {
                                aspect_ratio: cam.aspect_ratio,
                                ..Default::default()
                            },
                        ),
                        ..Camera::pbr_3d()
                    },
                    sky_owner: Some(owner_id),
                }),
                total_cameras,
                model_cam_count,
            );
        }

        let reason = if !self.cameras.is_empty() {
            "Authored PBR cameras exist, but none are enabled and visible"
        } else if model_cam_count > 0 {
            "Enabled embedded cameras exist, but none are visible"
        } else if disabled_model_cams > 0 {
            "Model contains embedded camera(s), but ModelScene3dSource.enable_cameras is false"
        } else if !self.missing_models.is_empty() {
            "No authored PBR camera in scene (model assets pending or missing)"
        } else {
            "No authored PBR camera or enabled model camera in scene"
        };
        (
            Preview3dCameraStatus::NoAuthoredCamera {
                reason: reason.to_owned(),
            },
            None,
            total_cameras,
            model_cam_count,
        )
    }

    pub fn update_studio(&mut self, world: &mut World, entities: &HashMap<EntityUuid, Entity>) {
        let visible = |id: &EntityUuid| {
            entities
                .get(id)
                .and_then(|&entity| world.get::<InheritedVisibility>(entity))
                .copied()
                .is_some_and(InheritedVisibility::get)
        };
        let (scene_lights, model_lights) = self.visible_light_counts(world, entities);
        let has_authored_light = scene_lights + model_lights > 0;
        let has_authored_ambient = self.ambient.iter().any(visible);

        let active = self
            .view_mode
            .is_game_camera()
            .then(|| self.resolve_active_game_camera(world, entities).1)
            .flatten();
        let fallback_sky = |id: &EntityUuid, sky: &AuthoredSky| {
            if !visible(id) {
                return false;
            }
            if !self.view_mode.is_game_camera() {
                return true;
            }
            if sky.camera_owned {
                return false;
            }
            let layers = entities
                .get(id)
                .and_then(|&e| world.get::<RenderLayers>(e))
                .copied()
                .unwrap_or_default();
            let mask = active.as_ref().map_or(RenderLayers::DEFAULT, |resolved| {
                resolved.camera.render_layers
            });
            mask.intersects(layers)
        };
        let authored_sky = active
            .as_ref()
            .and_then(|resolved| resolved.sky_owner)
            .filter(visible)
            .and_then(|id| self.skies.get(&id))
            .or_else(|| {
                self.skies
                    .iter()
                    .find_map(|(id, sky)| fallback_sky(id, sky).then_some(sky))
            })
            .map(|sky| sky.components.clone());

        if self.view_mode.is_game_camera() {
            self.studio_fill_active = false;
            let mut studio = world.entity_mut(self.studio);
            set_optional(&mut studio, None::<DirectionalLight>);
            set_optional(&mut studio, None::<AmbientLight>);

            let (sky, gradient) = authored_sky.unwrap_or((None, None));
            let mut camera = world.entity_mut(self.camera);
            set_optional(&mut camera, sky);
            set_optional(&mut camera, gradient);
            if let Some(mut outline) = camera.get_mut::<OutlineSettings3d>() {
                outline.enabled = false;
            }
            return;
        }

        let fallback = !has_authored_light;
        let ambient = !has_authored_ambient;
        self.studio_fill_active = fallback;
        let mut studio = world.entity_mut(self.studio);
        set_optional(
            &mut studio,
            fallback.then_some(DirectionalLight {
                intensity: 3.2,
                color: Color::rgb(1.0, 0.94, 0.86),
                shadows_enabled: false,
            }),
        );
        set_optional(
            &mut studio,
            (fallback && ambient).then_some(AmbientLight {
                color: Color::rgb(0.81, 0.89, 1.0),
                intensity: 0.42,
            }),
        );
        let (sky, gradient) = authored_sky.unwrap_or_else(|| {
            (
                None,
                fallback.then_some(ProceduralSky {
                    zenith: Color::rgb(0.024, 0.041, 0.072),
                    horizon: Color::rgb(0.11, 0.145, 0.19),
                    ground: Color::rgb(0.032, 0.042, 0.058),
                }),
            )
        });
        let mut camera = world.entity_mut(self.camera);
        set_optional(&mut camera, sky);
        set_optional(&mut camera, gradient);
        if let Some(mut outline) = camera.get_mut::<OutlineSettings3d>() {
            outline.enabled = true;
        }
    }

    pub fn live_observations(
        &self,
        world: &World,
        entities: &HashMap<EntityUuid, Entity>,
        asset_errors: &BTreeMap<AssetProductRef, String>,
    ) -> Preview3dLiveObservations {
        let visible = |id: &EntityUuid| {
            entities
                .get(id)
                .and_then(|&entity| world.get::<InheritedVisibility>(entity))
                .copied()
                .is_some_and(InheritedVisibility::get)
        };
        let (scene_lights, model_lights) = self.visible_light_counts(world, entities);
        let (camera, _, authored_camera_count, model_camera_count) =
            self.resolve_active_game_camera(world, entities);

        let proxies = self
            .proxied
            .iter()
            .filter(|(id, _)| visible(id))
            .map(|(&entity, reason)| Preview3dProxyEntry {
                entity,
                name: self.names.get(&entity).cloned().unwrap_or_default(),
                reason: reason.clone(),
            })
            .collect();

        let mut missing_products = Vec::new();
        let mut push_missing = |map: &HashMap<EntityUuid, AssetProductRef>, kind: &str| {
            let mut entries: Vec<(EntityUuid, AssetProductRef)> =
                map.iter().map(|(&id, &product)| (id, product)).collect();
            entries.sort_by_key(|(id, product)| (*id, *product));
            for (entity, product) in entries {
                let reason = asset_errors.get(&product).cloned().unwrap_or_else(|| {
                    "Asset product pending preparation or missing from project database".to_owned()
                });
                missing_products.push(Preview3dMissingProduct {
                    entity,
                    product,
                    kind: kind.to_owned(),
                    reason,
                });
            }
        };
        push_missing(&self.missing_models, "model");
        push_missing(&self.missing_meshes, "mesh");
        push_missing(&self.missing_materials, "material");
        push_missing(&self.missing_skies, "skybox_image");

        Preview3dLiveObservations {
            camera: Some(camera),
            studio_fill_active: !self.view_mode.is_game_camera() && self.studio_fill_active,
            authored_light_count: scene_lights + model_lights,
            model_light_count: model_lights,
            authored_camera_count,
            model_camera_count,
            proxies,
            missing_products,
        }
    }

    pub fn prepare_view(
        &mut self,
        world: &mut World,
        camera: ViewportCamera3D,
        extent: Extent2d,
        shading: CameraShading3d,
        selection: &[EntityUuid],
        entities: &HashMap<EntityUuid, Entity>,
    ) -> Result<(), PreviewError> {
        world.insert_resource(self.quality_tier);
        world.insert_resource(ShadowConfig3d::for_quality_tier(self.quality_tier));
        self.update_studio(world, entities);

        if selection.len() != self.selected.len()
            || selection.iter().any(|id| !self.selected.contains(id))
        {
            self.scratch.clear();
            self.scratch.extend(selection.iter().copied());
            for id in self.selected.symmetric_difference(&self.scratch) {
                if let Some(&entity) = entities.get(id) {
                    outline(world, entity, self.scratch.contains(id));
                }
            }
            std::mem::swap(&mut self.selected, &mut self.scratch);
        }

        let size = camera.panel_size().as_vec2();
        let mut viewport = ViewportRect::from_extent(extent).ok_or(PreviewError::InvalidExtent)?;

        if self.view_mode.is_game_camera() {
            let (_, resolved, _, _) = self.resolve_active_game_camera(world, entities);
            let game_camera = resolved.as_ref().map(|resolved| resolved.entity);
            let origin_exempt = resolved
                .as_ref()
                .is_some_and(|resolved| is_origin_exempt(world, resolved.entity));
            let (transform, affine_override, mut game) = if let Some(resolved) = resolved {
                let global = presentation_affine(world, resolved.entity)
                    .ok_or(PreviewError::InvalidCamera)?;
                viewport = match (
                    resolved.camera.viewport,
                    resolved.camera.normalized_viewport,
                ) {
                    (None, None) => viewport,
                    (None, Some(edges)) => {
                        edges.resolve(extent).ok_or(PreviewError::InvalidCamera)?
                    }
                    (Some(rect), None) => ViewportRect::new(
                        rect.physical_x,
                        rect.physical_y,
                        rect.physical_width
                            .min(extent.width.saturating_sub(rect.physical_x)),
                        rect.physical_height
                            .min(extent.height.saturating_sub(rect.physical_y)),
                    )
                    .ok_or(PreviewError::InvalidCamera)?,
                    _ => return Err(PreviewError::InvalidCamera),
                };
                let aspect = resolved
                    .camera
                    .pbr()
                    .ok_or(PreviewError::InvalidCamera)?
                    .aspect_ratio
                    .or(Some(
                        viewport.physical_width as f32 / viewport.physical_height as f32,
                    ));
                let valid = |affine: Affine3A| {
                    resolved
                        .camera
                        .projection
                        .view_mapping_for_aspect(affine.into(), viewport, aspect)
                        .is_some()
                };
                if !valid(global) {
                    return Err(PreviewError::InvalidCamera);
                }
                let affine_override = Some(SpatialAffineOverride(global.as_daffine3()));
                let transform = Transform::try_from_affine(global)
                    .filter(|pose| valid(pose.affine()))
                    .or_else(|| {
                        let position = Vec3::from(global.translation);
                        let forward = global.transform_vector3(Vec3::NEG_Z);
                        let up = global.transform_vector3(Vec3::Y);
                        Transform::from_looking_to(position, forward, up)
                            .filter(|pose| valid(pose.affine()))
                    })
                    .ok_or(PreviewError::InvalidCamera)?;
                (transform, affine_override, resolved.camera)
            } else {
                let transform =
                    Transform::from_looking_to(camera.position(), camera.forward(), camera.up())
                        .ok_or(PreviewError::InvalidCamera)?;
                (
                    transform,
                    None,
                    Camera {
                        projection: projection_from_viewport(camera.projection()),
                        ..Camera::pbr_3d()
                    },
                )
            };

            let gtao = game_camera
                .and_then(|e| world.get::<GtaoSettings>(e))
                .copied();
            let mut entity = world.entity_mut(self.camera);
            entity.insert(transform);
            set_optional(&mut entity, affine_override);
            set_optional(&mut entity, origin_exempt.then_some(OriginExempt));
            set_optional(&mut entity, gtao);
            if let Some(mut outline) = entity.get_mut::<OutlineSettings3d>() {
                outline.enabled = false;
            }
            let mut view = entity
                .get_mut::<Camera>()
                .ok_or(PreviewError::MissingCamera)?;
            game.target = view.target;
            game.clear_color.get_or_insert(Color::BLACK);
            let config = game.pbr_mut().ok_or(PreviewError::InvalidCamera)?;
            config
                .aspect_ratio
                .get_or_insert(viewport.physical_width as f32 / viewport.physical_height as f32);
            config.history_cut = view.pbr().and_then(|c| c.history_cut);
            if !view.enabled || self.last_game_camera != game_camera {
                game.reset_history();
            }
            self.last_game_camera = game_camera;
            *view = game.with_viewport(viewport);
            return Ok(());
        }

        let transform =
            Transform::from_looking_to(camera.position(), camera.forward(), camera.up())
                .ok_or(PreviewError::InvalidCamera)?;
        let mut entity = world.entity_mut(self.camera);
        entity.insert(transform);
        set_optional(&mut entity, None::<SpatialAffineOverride>);
        set_optional(&mut entity, None::<OriginExempt>);
        set_optional(
            &mut entity,
            (shading == CameraShading3d::AmbientOcclusion).then(GtaoSettings::default),
        );
        if let Some(mut outline) = entity.get_mut::<OutlineSettings3d>() {
            outline.enabled = true;
        }
        let mut view = entity
            .get_mut::<Camera>()
            .ok_or(PreviewError::MissingCamera)?;
        if self.last_game_camera.take().is_some() || !view.enabled {
            view.reset_history();
        }
        view.enabled = true;
        view.order = 0;
        view.viewport_clear = false;
        view.render_layers = RenderLayers::DEFAULT;
        view.viewport = Some(viewport);
        view.clear_color = Some(STUDIO_CLEAR_COLOR);
        let config = view.pbr_mut().ok_or(PreviewError::InvalidCamera)?;
        config.shading = shading;
        config.exposure = 0.;
        config.aspect_ratio = Some(size.x / size.y);
        config.msaa = MsaaSamples::Off;
        view.projection = projection_from_viewport(camera.projection());
        Ok(())
    }
}

fn projection_from_viewport(projection: ViewportProjection3D) -> CameraProjection {
    match projection {
        ViewportProjection3D::Perspective {
            fov_y_radians,
            near,
        } => CameraProjection::Perspective {
            fov_y: fov_y_radians,
            near,
            far: None,
        },
        ViewportProjection3D::Orthographic {
            vertical_size,
            near,
            far,
        } => CameraProjection::Orthographic {
            zoom: 1.,
            height: vertical_size,
            near,
            far,
        },
    }
}

fn proxy_reason(row: &SceneRow, marker: SpatialMarker) -> &'static str {
    if row.model.is_some() {
        "ModelScene3dSource product pending or missing; showing clay proxy"
    } else if row.mesh_3d.is_some() {
        "Mesh3d product pending or missing; showing clay proxy"
    } else if marker.collider.is_some() {
        "Collider3dSource rendered as a procedural clay proxy mesh"
    } else {
        "3D entity rendered as a procedural bounds proxy"
    }
}

impl Instance {
    fn spawn(
        world: &mut World,
        parent: Entity,
        model: &Arc<PreparedModel>,
        options: SpawnInstanceOptions,
        clay: &StandardMaterial,
    ) -> Self {
        let nodes: Vec<_> = model
            .transforms
            .iter()
            .map(|pose| world.spawn(*pose).id())
            .collect();
        let mut meshes = Vec::new();
        let mut roots = Vec::new();
        let mut light_count = 0usize;
        let mut cameras = Vec::new();
        for ((node, &entity), skin) in model.model.nodes().iter().zip(&nodes).zip(&model.skins) {
            let owner = match node.parent {
                Some(index) => nodes[index as usize],
                None => {
                    roots.push(entity);
                    parent
                }
            };
            world.entity_mut(entity).insert(ChildOf(owner));
            for primitive in &node.primitives {
                let surface = options
                    .material
                    .or(primitive.material)
                    .map_or_else(|| clay.clone(), StandardMaterial::product);
                let mut child = world.spawn((
                    ChildOf(entity),
                    Mesh3d::product(primitive.mesh),
                    surface,
                    Transform::IDENTITY,
                ));
                if let Some(layers) = options.layers {
                    child.insert(layers);
                }
                if options.not_shadow_caster {
                    child.insert(NotShadowCaster);
                }
                if options.not_shadow_receiver {
                    child.insert(NotShadowReceiver);
                }
                if let Some(skin) = skin {
                    child.insert(skin.clone());
                }
                let weights = node
                    .morph_weights
                    .as_deref()
                    .unwrap_or_else(|| model.meshes[&primitive.mesh].default_morph_weights());
                if !weights.is_empty() {
                    child.insert(MorphWeights3d {
                        weights: weights.to_vec(),
                    });
                }
                meshes.push(child.id());
            }
            if let Some(light) = &node.light
                && spawn_model_light(world, entity, light, options.enable_shadows, options.layers)
            {
                light_count += 1;
            }
            if let Some(camera) = &node.camera
                && let Some(embedded) = spawn_model_camera(
                    world,
                    entity,
                    node.id,
                    &node.name,
                    camera,
                    options.enable_cameras,
                )
            {
                cameras.push(embedded);
            }
        }
        Self {
            model: Arc::clone(model),
            material: options.material,
            enable_cameras: options.enable_cameras,
            enable_shadows: options.enable_shadows,
            layers: options.layers,
            not_shadow_caster: options.not_shadow_caster,
            not_shadow_receiver: options.not_shadow_receiver,
            roots,
            meshes: meshes.into(),
            light_count,
            cameras,
        }
    }
}

fn spawn_model_light(
    world: &mut World,
    parent: Entity,
    light: &ModelLight,
    enable_shadows: bool,
    layers: Option<RenderLayers>,
) -> bool {
    let Some((scale, rotation, translation)) = light.local_axes.try_decompose_trs() else {
        return false;
    };
    let pose = Transform {
        scale,
        rotation,
        translation,
    };
    let [r, g, b] = light.color.to_array();
    let color = Color::rgb(r, g, b);
    let intensity = light.intensity;
    let mut child = world.spawn((ChildOf(parent), pose));
    if let Some(layers) = layers {
        child.insert(layers);
    }
    match light.kind {
        ModelLightKind::Directional => {
            child.insert(DirectionalLight {
                color,
                intensity,
                shadows_enabled: enable_shadows,
            });
        }
        ModelLightKind::Point { range } => {
            child.insert(PointLight {
                color,
                intensity,
                range: range.unwrap_or(f32::MAX),
                shadows_enabled: enable_shadows && range.is_some(),
            });
        }
        ModelLightKind::Spot {
            range,
            inner_angle,
            outer_angle,
        } => {
            child.insert(SpotLight {
                color,
                intensity,
                range: range.unwrap_or(f32::MAX),
                inner_angle,
                outer_angle,
                shadows_enabled: enable_shadows && range.is_some(),
            });
        }
    }
    true
}

fn spawn_model_camera(
    world: &mut World,
    parent: Entity,
    node_id: EntityUuid,
    node_name: &str,
    camera: &ModelCamera,
    enabled: bool,
) -> Option<ModelEmbeddedCamera> {
    let (scale, rotation, translation) = camera.local_axes.try_decompose_trs()?;
    let pose = Transform {
        scale,
        rotation,
        translation,
    };
    let (projection, aspect_ratio) = match camera.projection {
        ModelCameraProjection::Perspective {
            vertical_fov,
            aspect_ratio,
            near,
            far,
        } => (
            CameraProjection::Perspective {
                fov_y: vertical_fov,
                near,
                far,
            },
            aspect_ratio,
        ),
        ModelCameraProjection::Orthographic {
            half_width,
            half_height,
            near,
            far,
        } => (
            CameraProjection::Orthographic {
                zoom: 1.,
                height: half_height * 2.0,
                near,
                far,
            },
            Some(half_width / half_height),
        ),
    };
    let entity = world.spawn((ChildOf(parent), pose)).id();
    let name = camera
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| node_name.to_owned());
    Some(ModelEmbeddedCamera {
        entity,
        node_id,
        name,
        enabled,
        projection,
        aspect_ratio,
    })
}

fn outline(world: &mut World, entity: Entity, selected: bool) {
    let value = selected.then_some(Outline3d::VISIBLE.with_color(ORANGE));
    set_optional(&mut world.entity_mut(entity), value);
    if let Some(instance) = world.get::<Instance>(entity) {
        for &child in Arc::clone(&instance.meshes).iter() {
            set_optional(&mut world.entity_mut(child), value);
        }
    }
}

fn stage_products<T: Asset + Clone>(
    server: &mut AssetServer,
    batch: &mut AssetBatch,
    old: &HashMap<AssetProductRef, T>,
    new: &HashMap<AssetProductRef, T>,
    changed: impl Fn(&AssetProductRef) -> bool,
) -> Result<(), PreviewError> {
    for (&key, value) in new {
        server.validate_product_type::<T>(key)?;
        if changed(&key) {
            batch.stage(server.reserve_product::<T>(key)?, Some(value.clone()));
        }
    }
    for key in old.keys() {
        if !new.contains_key(key)
            && let Some(handle) = server.get_product_handle::<T>(*key)
        {
            batch.stage(handle, None);
        }
    }
    Ok(())
}
