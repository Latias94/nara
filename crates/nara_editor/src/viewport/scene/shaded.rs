use super::super::assets::{PreparedModel, Surfaces};
use super::*;
use nara_asset::{Asset, AssetBatch, AssetServer, TextureRef};
use nara_editor_core::viewport3d::ViewportProjection3D;
use nara_render_3d::{
    GtaoSettings, Mesh3d, Outline3d, OutlineSettings3d, ProceduralSky, Projection3d, Skybox,
    StandardMaterial,
};
use nara_render_data::geometry;
use nara_scene::spatial::MorphWeights3d;
use std::sync::Arc;

const ORANGE: Color = Color::rgb(1.0, 0.58, 0.12);

pub(super) struct ShadedScene {
    pub camera: Entity,
    pub markers: BTreeMap<EntityUuid, SpatialMarker>,
    studio: Entity,
    lights: HashSet<EntityUuid>,
    ambient: HashSet<EntityUuid>,
    skies: BTreeMap<EntityUuid, (Option<Skybox>, Option<ProceduralSky>)>,
    models: HashMap<AssetProductRef, Arc<PreparedModel>>,
    pub selected: HashSet<EntityUuid>,
    pub missing_models: HashMap<EntityUuid, AssetProductRef>,
    scratch: HashSet<EntityUuid>,
    surfaces: Surfaces,
    cube: Mesh3d,
    clay: StandardMaterial,
}

#[derive(Component)]
pub(super) struct Instance {
    pub(super) model: Arc<PreparedModel>,
    material: Option<AssetProductRef>,
    roots: Vec<Entity>,
    meshes: Arc<[Entity]>,
}

#[derive(Component, PartialEq)]
pub(super) struct Proxy(Option<ColliderOverlay3d>, Aabb3d);

impl Proxy {
    fn mesh(&self, cube: &Mesh3d) -> Result<Mesh3d, ViewportError> {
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
    pub fn new(world: &mut World, target: Handle<RenderImage2d>) -> Result<Self, ViewportError> {
        let camera = world
            .spawn((
                Camera3d {
                    enabled: false,
                    target: RenderTarget::Image(target),
                    clear_color: Some(Color::rgb(0.032, 0.042, 0.058)),
                    shading: CameraShading3d::Lit,
                    ..Default::default()
                },
                Transform3d::IDENTITY,
                OutlineSettings3d {
                    enabled: true,
                    color: ORANGE,
                    width_px: 2.0,
                },
            ))
            .id();
        let studio = world
            .spawn(Transform3d::from_xyz(3.0, 6.0, 2.0).looking_at(Vec3::ZERO, Vec3::Y))
            .id();
        let scene = Self {
            camera,
            studio,
            markers: BTreeMap::new(),
            lights: HashSet::new(),
            ambient: HashSet::new(),
            skies: BTreeMap::new(),
            models: HashMap::new(),
            selected: HashSet::new(),
            missing_models: HashMap::new(),
            scratch: HashSet::new(),
            surfaces: Surfaces::default(),
            cube: Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
            clay: StandardMaterial::matte(Color::rgb(0.48, 0.53, 0.61), 0.72),
        };
        scene.update_studio(world, &HashMap::new());
        Ok(scene)
    }

    pub fn models_changed(&self, assets: Option<&PreviewAssets>) -> bool {
        let Some(assets) = assets else {
            return !self.models.is_empty()
                || !self.surfaces.materials.is_empty()
                || !self.surfaces.images.is_empty();
        };
        !self.surfaces.same_content(&assets.surfaces)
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
    ) -> Result<Option<AssetServer>, ViewportError> {
        if !self.models_changed(assets) {
            return Ok(None);
        }
        // Claims on this private catalogue also detect conflicting types within the new batch.
        let mut server = world.resource::<AssetServer>().clone();
        let empty = PreviewAssets::default();
        let next = assets.unwrap_or(&empty);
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
        self.models = assets.map(|a| a.models.clone()).unwrap_or_default();
        self.surfaces = assets.map(|a| a.surfaces.clone()).unwrap_or_default();
    }

    pub fn prepare_rows(
        &self,
        world: &World,
        entities: &HashMap<EntityUuid, Entity>,
        assets: Option<&PreviewAssets>,
        rows: &mut [SceneRow],
    ) -> Result<(), ViewportError> {
        for row in rows {
            let Some(marker) = row.bounds.as_mut() else {
                continue;
            };
            let model = row
                .model
                .as_ref()
                .and_then(|source| assets?.models.get(&source.model));
            if let Some(model) = model {
                marker.bounds = model.bounds;
                continue;
            }
            marker.empty = marker.collider.is_none()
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
        self.missing_models.remove(id);
        self.lights.remove(id);
        self.ambient.remove(id);
        self.skies.remove(id);
    }

    pub fn apply(
        &mut self,
        world: &mut World,
        entity: Entity,
        row: &mut SceneRow,
        images: &HashMap<AssetId, PreviewImage>,
    ) {
        self.remove(&row.id);
        let mut object = world.entity_mut(entity);
        set_optional(&mut object, row.directional);
        set_optional(&mut object, row.point);
        set_optional(&mut object, row.spot);
        set_optional(&mut object, row.ambient);
        set_optional(&mut object, row.sky);
        set_optional(&mut object, row.gradient);
        let model = row
            .model
            .as_ref()
            .and_then(|source| self.models.get(&source.model));
        if model.is_none()
            && let Some(source) = &row.model
        {
            self.missing_models.insert(row.id, source.model);
        }
        let material = row
            .model
            .as_ref()
            .and_then(|source| source.material)
            .filter(|key| self.surfaces.materials.contains_key(key));
        if let Some(instance) = object.get::<Instance>()
            && (model.is_none_or(|m| !Arc::ptr_eq(m, &instance.model))
                || material != instance.material)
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
            self.skies.insert(row.id, (sky, row.gradient));
        }
        if let Some((shape, mesh)) = row.proxy.take() {
            object.insert((shape, mesh, self.clay.clone()));
        } else if model.is_some() || marker.empty {
            object.remove::<(Proxy, Mesh3d, StandardMaterial)>();
        }
        let selected = self.selected.contains(&row.id);
        let spawned = if let Some(model) = model
            && !object.contains::<Instance>()
        {
            let instance = Instance::spawn(world, entity, model, material, &self.clay);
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

    pub fn update_studio(&self, world: &mut World, entities: &HashMap<EntityUuid, Entity>) {
        let visible = |id: &EntityUuid| {
            entities
                .get(id)
                .and_then(|&entity| world.get::<InheritedVisibility>(entity))
                .is_some_and(|v| v.get())
        };
        let fallback = !self.lights.iter().any(visible);
        let ambient = !self.ambient.iter().any(visible);
        let sky = self
            .skies
            .iter()
            .find(|(id, _)| visible(id))
            .map(|(_, sky)| sky.clone());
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
        let (sky, gradient) = sky.unwrap_or_else(|| {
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
    }

    pub fn prepare_view(
        &mut self,
        world: &mut World,
        camera: ViewportCamera3D,
        extent: Extent2d,
        shading: CameraShading3d,
        selection: &[EntityUuid],
        entities: &HashMap<EntityUuid, Entity>,
    ) -> Result<(), ViewportError> {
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
        let transform =
            Transform3d::from_looking_to(camera.position(), camera.forward(), camera.up())
                .ok_or(ViewportError::InvalidCamera)?;
        let size = camera.panel_size().as_vec2();
        let mut entity = world.entity_mut(self.camera);
        entity.insert(transform);
        set_optional(
            &mut entity,
            (shading == CameraShading3d::AmbientOcclusion).then(GtaoSettings::default),
        );
        let mut view = entity
            .get_mut::<Camera3d>()
            .ok_or(ViewportError::MissingCamera)?;
        view.enabled = true;
        view.viewport =
            Some(ViewportRect::from_extent(extent).ok_or(ViewportError::InvalidExtent)?);
        view.shading = shading;
        view.aspect_ratio = Some(size.x / size.y);
        view.projection = match camera.projection() {
            ViewportProjection3D::Perspective {
                fov_y_radians,
                near,
            } => Projection3d::Perspective {
                fov_y: fov_y_radians,
                near,
                far: None,
            },
            ViewportProjection3D::Orthographic {
                vertical_size,
                near,
                far,
            } => Projection3d::Orthographic {
                viewport_height: vertical_size,
                near,
                far,
            },
        };
        Ok(())
    }
}

impl Instance {
    fn spawn(
        world: &mut World,
        parent: Entity,
        model: &Arc<PreparedModel>,
        material: Option<AssetProductRef>,
        clay: &StandardMaterial,
    ) -> Self {
        let nodes: Vec<_> = model
            .transforms
            .iter()
            .map(|pose| world.spawn(*pose).id())
            .collect();
        let mut meshes = Vec::new();
        let mut roots = Vec::new();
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
                let surface = material
                    .or(primitive.material)
                    .map_or_else(|| clay.clone(), StandardMaterial::product);
                let mut child = world.spawn((
                    ChildOf(entity),
                    Mesh3d::product(primitive.mesh),
                    surface,
                    Transform3d::IDENTITY,
                ));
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
        }
        Self {
            model: Arc::clone(model),
            material,
            roots,
            meshes: meshes.into(),
        }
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
) -> Result<(), ViewportError> {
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
