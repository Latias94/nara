use super::super::assets::PreparedModel;
use super::*;
use nara_asset::{Asset, AssetServer, TextureRef};
use nara_editor_core::viewport3d::ViewportProjection3D;
use nara_render_3d::{
    GtaoSettings, Mesh3d, Outline3d, OutlineSettings3d, ProceduralSky, Projection3d, Skybox,
    StandardMaterial,
};
use nara_render_data::geometry;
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
    selected: HashSet<EntityUuid>,
    cube: Mesh3d,
    clay: StandardMaterial,
}

#[derive(Component)]
struct Instance {
    model: Arc<PreparedModel>,
    material: Option<AssetProductRef>,
    roots: Vec<Entity>,
    meshes: Vec<Entity>,
}

#[derive(Component, PartialEq)]
struct Proxy(Option<ColliderOverlay3d>, Aabb3d);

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
            cube: Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
            clay: StandardMaterial::matte(Color::rgb(0.48, 0.53, 0.61), 0.72),
        };
        scene.update_studio(world);
        Ok(scene)
    }

    pub fn models_changed(&self, assets: Option<&PreviewAssets>) -> bool {
        let Some(assets) = assets else {
            return !self.models.is_empty();
        };
        self.models.len() != assets.models.len()
            || self.models.iter().any(|(key, old)| {
                assets
                    .models
                    .get(key)
                    .is_none_or(|model| !Arc::ptr_eq(model, old))
            })
    }

    pub fn publish_models(
        &mut self,
        world: &mut World,
        assets: Option<&PreviewAssets>,
    ) -> Result<(), ViewportError> {
        if !self.models_changed(assets) {
            return Ok(());
        }
        let next = assets.map(|a| a.models.clone()).unwrap_or_default();
        for (key, previous) in &self.models {
            if !next.contains_key(key) {
                publish_model(world, Some(previous), None)?;
            }
        }
        for (key, model) in &next {
            let previous = self.models.get(key);
            if previous.is_none_or(|old| !Arc::ptr_eq(old, model)) {
                publish_model(world, previous.map(Arc::as_ref), Some(model))?;
            }
        }
        self.models = next;
        Ok(())
    }

    pub fn remove(&mut self, id: &EntityUuid) {
        self.markers.remove(id);
        self.lights.remove(id);
        self.ambient.remove(id);
        self.skies.remove(id);
    }

    pub fn apply(
        &mut self,
        world: &mut World,
        entity: Entity,
        row: &SceneRow,
        images: &HashMap<AssetId, PreviewImage>,
    ) -> Result<(), ViewportError> {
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
        let material = row.model.as_ref().and_then(|source| source.material);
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
        let Some(mut marker) = row.bounds else {
            object.remove::<(Proxy, Mesh3d, StandardMaterial, Outline3d)>();
            return Ok(());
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
        let light_only = marker.light.is_some()
            || row.ambient.is_some()
            || row.sky.is_some()
            || row.gradient.is_some();
        let proxy = model.is_none() && (marker.collider.is_some() || !light_only);
        if proxy {
            let shape = Proxy(marker.collider, marker.bounds);
            if object.get::<Proxy>() != Some(&shape) {
                let mesh = shape.mesh(&self.cube)?;
                object.insert((shape, mesh, self.clay.clone()));
            }
        } else {
            object.remove::<(Proxy, Mesh3d, StandardMaterial)>();
        }
        if let Some(model) = model {
            marker.bounds = model.bounds;
            if !object.contains::<Instance>() {
                let instance = Instance::spawn(world, entity, model, material, &self.clay);
                world.entity_mut(entity).insert(instance);
            }
        }
        marker.empty = !proxy && model.is_none();
        self.markers.insert(row.id, marker);
        outline(world, entity, self.selected.contains(&row.id));
        Ok(())
    }

    pub fn update_studio(&self, world: &mut World) {
        let fallback = self.lights.is_empty();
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
            (fallback && self.ambient.is_empty()).then_some(AmbientLight {
                color: Color::rgb(0.81, 0.89, 1.0),
                intensity: 0.42,
            }),
        );
        let (sky, gradient) = self.skies.values().next().cloned().unwrap_or_else(|| {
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
        let selected = selection.iter().copied().collect::<HashSet<_>>();
        for id in self.selected.symmetric_difference(&selected) {
            if let Some(&entity) = entities.get(id) {
                outline(world, entity, selected.contains(id));
            }
        }
        self.selected = selected;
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
        let mut instance = Self {
            model: Arc::clone(model),
            material,
            roots: Vec::new(),
            meshes: Vec::new(),
        };
        for (node, &entity) in model.model.nodes().iter().zip(&nodes) {
            let owner = match node.parent {
                Some(index) => nodes[index as usize],
                None => {
                    instance.roots.push(entity);
                    parent
                }
            };
            world.entity_mut(entity).insert(ChildOf(owner));
            for primitive in &node.primitives {
                let surface = material
                    .or(primitive.material)
                    .map_or_else(|| clay.clone(), StandardMaterial::product);
                instance.meshes.push(
                    world
                        .spawn((
                            ChildOf(entity),
                            Mesh3d::product(primitive.mesh),
                            surface,
                            Transform3d::IDENTITY,
                        ))
                        .id(),
                );
            }
        }
        instance
    }
}

fn outline(world: &mut World, entity: Entity, selected: bool) {
    let value = selected.then_some(Outline3d::VISIBLE.with_color(ORANGE));
    set_optional(&mut world.entity_mut(entity), value);
    if let Some(instance) = world.get::<Instance>(entity) {
        for child in instance.meshes.clone() {
            set_optional(&mut world.entity_mut(child), value);
        }
    }
}

fn publish_model(
    world: &mut World,
    old: Option<&PreparedModel>,
    new: Option<&PreparedModel>,
) -> Result<(), ViewportError> {
    publish_products(world, old.map(|m| &m.images), new.map(|m| &m.images))?;
    publish_products(world, old.map(|m| &m.materials), new.map(|m| &m.materials))?;
    publish_products(world, old.map(|m| &m.meshes), new.map(|m| &m.meshes))
}

fn publish_products<T: Asset + Clone>(
    world: &mut World,
    old: Option<&HashMap<AssetProductRef, T>>,
    new: Option<&HashMap<AssetProductRef, T>>,
) -> Result<(), ViewportError> {
    let mut server = world.resource_mut::<AssetServer>();
    let mut pending = Vec::new();
    let mut retired = Vec::new();
    for (&key, value) in new.into_iter().flatten() {
        pending.push((server.reserve_product::<T>(key)?, value.clone()));
    }
    for key in old.into_iter().flat_map(HashMap::keys) {
        if new.is_none_or(|new| !new.contains_key(key))
            && let Some(handle) = server.get_product_handle::<T>(*key)
        {
            retired.push(handle);
        }
    }
    publish_assets(world, pending, retired)
}
