use super::super::assets::{PreparedModel, Surfaces};
use super::*;
use nara_asset::{Asset, AssetBatch, AssetServer, AssetSlot, TextureRef};
use nara_editor_core::viewport::Preview3dViewMode;
use nara_geometry_gen as geometry;
use nara_render_3d::{
    Mesh3d, Outline3d, OutlineSettings3d, ProceduralSky, RenderLayers, RenderQualityTier,
    ShadowConfig3d, Skybox, StandardMaterial,
};
use std::sync::Arc;

mod camera;
mod instance;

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
