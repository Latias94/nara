use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    sync::{Arc, Weak},
};

use nara_asset::{
    Asset, AssetId, AssetProductRef, AssetServer, AssetSlotRevision, AssetStates, Assets, Handle,
    LoadState,
    image::ImageAsset,
    load_asset_product_sync,
    model::{
        Material3dAsset, MeshAsset, ModelAsset, ModelCamera, ModelCameraProjection, ModelLight,
        ModelLightKind, ModelLocalAxes, SkeletonAsset,
    },
};
use nara_core::{Affine3A, Color, EntityUuid, Mat3, Vec3};
use nara_ecs::{Entity, Resource, World};
use nara_scene::{
    Name,
    animation::PropertyAnimationClip,
    components::{MeshCollider3d, MeshColliderMode},
    spatial::{ChildOf, MorphWeights3d, Transform3d},
};

use crate::{
    Camera3d, DirectionalLight, Mesh3d, MeshSkin3d, PointLight, Projection3d, SpotLight,
    StandardMaterial,
};

use super::{
    ModelAnimations, ModelInstance3d, ModelMorphWeights, ModelNode3d, ModelScene3d, ModelSceneError,
};

pub(super) struct AssetSnapshot {
    mount: u64,
    model: AssetSlotRevision,
    products: BTreeMap<AssetId, Option<AssetSlotRevision>>,
}

impl AssetSnapshot {
    pub(super) fn capture(
        world: &World,
        model: Handle<ModelAsset>,
    ) -> Result<Self, ModelSceneError> {
        Ok(Self {
            mount: mount_generation(world),
            model: resident(world, model)?.slot_revision(model),
            products: BTreeMap::new(),
        })
    }

    pub(super) fn is_current(&self, world: &World, model: Handle<ModelAsset>) -> bool {
        mount_generation(world) == self.mount
            && world
                .get_resource::<Assets<ModelAsset>>()
                .is_some_and(|models| models.slot_revision(model) == self.model)
            && self
                .products
                .iter()
                .all(|(id, revision)| revision.as_ref() == published_revision(world, *id))
    }

    fn link<T: Asset>(
        &mut self,
        world: &mut World,
        product: AssetProductRef,
    ) -> Result<Handle<T>, ModelSceneError> {
        let result = load_asset_product_sync::<T>(world, product);
        if let Some(handle) = world
            .get_resource::<AssetServer>()
            .and_then(|server| server.get_product_handle::<T>(product))
        {
            self.record(world, handle.id());
        }
        Ok(result?)
    }

    fn record(&mut self, world: &World, id: AssetId) {
        self.products
            .insert(id, published_revision(world, id).cloned());
    }
}

fn mount_generation(world: &World) -> u64 {
    world
        .get_resource::<AssetServer>()
        .map_or(0, AssetServer::runtime_source_generation)
}

fn published_revision(world: &World, id: AssetId) -> Option<&AssetSlotRevision> {
    world
        .get_resource::<AssetStates>()?
        .published_slot_revision(id)
}

fn resident(
    world: &World,
    handle: Handle<ModelAsset>,
) -> Result<&Assets<ModelAsset>, ModelSceneError> {
    if let Some(assets) = world.get_resource::<Assets<ModelAsset>>()
        && assets.get(handle).is_some()
    {
        return Ok(assets);
    }
    if let Some(LoadState::Failed { message }) = world
        .get_resource::<AssetStates>()
        .and_then(|states| states.state(handle.id()))
        .map(nara_asset::AssetState::load_state)
    {
        return Err(ModelSceneError::FailedModel {
            id: handle.id(),
            message: message.clone(),
        });
    }
    Err(ModelSceneError::MissingModel(handle.id()))
}

#[derive(Resource)]
struct Snapshots<T: Asset>(HashMap<AssetId, (AssetSlotRevision, Weak<T>)>);

impl<T: Asset> Default for Snapshots<T> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

pub(crate) fn share<T: Asset + Clone>(
    world: &mut World,
    handle: Handle<T>,
) -> Result<Arc<T>, ModelSceneError> {
    world.init_resource::<Snapshots<T>>();
    world.resource_scope(|world, mut cache: nara_ecs::Mut<Snapshots<T>>| {
        let assets = world
            .get_resource::<Assets<T>>()
            .ok_or(ModelSceneError::MissingProduct(handle.id()))?;
        let value = assets
            .get(handle)
            .ok_or(ModelSceneError::MissingProduct(handle.id()))?;
        let current = assets.slot_revision(handle);
        if let Some((revision, value)) = cache.0.get(&handle.id())
            && *revision == current
            && let Some(value) = value.upgrade()
        {
            return Ok(value);
        }
        cache.0.retain(|_, (_, value)| value.strong_count() != 0);
        let value = Arc::new(value.clone());
        cache
            .0
            .insert(handle.id(), (current, Arc::downgrade(&value)));
        Ok(value)
    })
}

struct Node {
    id: EntityUuid,
    name: String,
    parent: Option<usize>,
    pose: Transform3d,
    primitives: Vec<(Arc<MeshAsset>, Arc<Material3dAsset>)>,
    skin: Option<(Arc<SkeletonAsset>, Vec<u32>)>,
    weights: Option<MorphWeights3d>,
    attachments: Vec<LocalAttachment>,
}

pub(super) struct PreparedModel {
    nodes: Vec<Node>,
    animations: ModelAnimations,
    animation_root: Option<EntityUuid>,
    collider: Option<MeshColliderMode>,
}

impl PreparedModel {
    pub(super) fn prepare(
        world: &mut World,
        request: &ModelScene3d,
        assets: &mut AssetSnapshot,
    ) -> Result<Self, ModelSceneError> {
        let source = resident(world, request.model)?
            .get(request.model)
            .ok_or(ModelSceneError::MissingModel(request.model.id()))?
            .clone();
        let overrides = &request.overrides;
        if let Some(id) = overrides.animation_root
            && !source.nodes().iter().any(|node| node.id == id)
        {
            return Err(ModelSceneError::AnimationRoot(id));
        }
        let animations = source
            .animation_clips()
            .iter()
            .copied()
            .map(|reference| {
                Ok((
                    reference,
                    assets.link::<PropertyAnimationClip>(world, reference)?,
                ))
            })
            .collect::<Result<Arc<[_]>, ModelSceneError>>()?;
        let default_material = Arc::new(Material3dAsset::default());
        let forced_material = overrides
            .material
            .map(|handle| {
                assets.record(world, handle.id());
                let material = share(world, handle)?;
                prepare_material(world, assets, material, overrides.albedo_anisotropy)
            })
            .transpose()?;
        let mut material_cache = HashMap::<_, Arc<Material3dAsset>>::new();
        let mut meshes = HashMap::<_, Arc<MeshAsset>>::new();
        let mut skeletons = HashMap::<_, Arc<SkeletonAsset>>::new();
        let mut nodes = Vec::with_capacity(source.nodes().len());
        for row in source.nodes() {
            let pose = Transform3d::try_from_affine(row.local_transform)
                .ok_or(ModelSceneError::LocalTransform(row.id))?;
            let skin = if let Some(skin) = &row.skin {
                let skeleton = resident_link(world, assets, &mut skeletons, skin.skeleton)?;
                if skeleton.joints().len() != skin.joints.len() {
                    return Err(crate::MeshSkinError::JointCount {
                        expected: skeleton.joints().len(),
                        actual: skin.joints.len(),
                    }
                    .into());
                }
                Some((skeleton, skin.joints.clone()))
            } else {
                None
            };
            let mut primitives = Vec::with_capacity(row.primitives.len());
            let mut weights = row.morph_weights.clone();
            for primitive in &row.primitives {
                let mesh = resident_link(world, assets, &mut meshes, primitive.mesh)?;
                if let Some((skeleton, _)) = &skin {
                    mesh.validate_skin(skeleton)?;
                }
                if !mesh.morph_targets().is_empty() || row.morph_weights.is_some() {
                    let weights =
                        weights.get_or_insert_with(|| mesh.default_morph_weights().to_vec());
                    if weights.len() != mesh.morph_targets().len() {
                        return Err(ModelSceneError::MorphWeights {
                            node: row.id,
                            expected: mesh.morph_targets().len(),
                            actual: weights.len(),
                        });
                    }
                }
                let material = match (&forced_material, primitive.material) {
                    (Some(material), _) => Arc::clone(material),
                    (None, None) => Arc::clone(&default_material),
                    (None, Some(reference)) => match material_cache.entry(reference) {
                        Entry::Occupied(cached) => Arc::clone(cached.get()),
                        Entry::Vacant(entry) => {
                            let handle = assets.link(world, reference)?;
                            let material = share(world, handle)?;
                            Arc::clone(entry.insert(prepare_material(
                                world,
                                assets,
                                material,
                                overrides.albedo_anisotropy,
                            )?))
                        }
                    },
                };
                primitives.push((mesh, material));
            }
            let mut attachments = Vec::new();
            if let Some(camera) = &row.camera {
                attachments.push(LocalAttachment::camera(
                    row.id,
                    camera,
                    overrides.enable_cameras,
                )?);
            }
            if let Some(light) = &row.light {
                attachments.push(LocalAttachment::light(
                    row.id,
                    light,
                    overrides.enable_shadows,
                )?);
            }
            nodes.push(Node {
                id: row.id,
                name: row.name.clone(),
                parent: row.parent.map(|parent| parent as usize),
                pose,
                primitives,
                skin,
                weights: weights.map(|weights| MorphWeights3d { weights }),
                attachments,
            });
        }
        Ok(Self {
            nodes,
            animations: ModelAnimations(animations),
            animation_root: overrides.animation_root,
            collider: overrides.collider,
        })
    }

    pub(super) fn spawn(
        self,
        world: &mut World,
        root: Entity,
    ) -> (ModelInstance3d, ModelAnimations) {
        let objects: Vec<_> = self
            .nodes
            .iter()
            .map(|node| {
                world
                    .spawn((
                        ModelNode3d(node.id),
                        Name::new(node.name.clone()),
                        node.pose,
                    ))
                    .id()
            })
            .collect();
        let mut roots = Vec::new();
        let mut by_id = BTreeMap::new();
        for (node, &entity) in self.nodes.into_iter().zip(&objects) {
            let parent = node.parent.map_or(root, |parent| objects[parent]);
            if parent == root {
                roots.push(entity);
            }
            by_id.insert(node.id, entity);
            let mut object = world.entity_mut(entity);
            object.insert(ChildOf(parent));
            if let Some(weights) = node.weights {
                object.insert(weights);
            }
            let skin = node.skin.map(|(skeleton, indices)| {
                let joints: Vec<_> = indices
                    .into_iter()
                    .map(|index| objects[index as usize])
                    .collect();
                MeshSkin3d::from_validated(skeleton, joints.into())
            });
            for (mesh, material) in node.primitives {
                let has_morphs = !mesh.morph_targets().is_empty();
                let collider = self.collider.map(|mode| MeshCollider3d {
                    mode,
                    mesh: Arc::clone(&mesh),
                });
                let mut primitive = world.spawn((
                    Mesh3d(mesh),
                    StandardMaterial(material),
                    Transform3d::IDENTITY,
                    ChildOf(entity),
                ));
                if let Some(skin) = &skin {
                    primitive.insert(skin.clone());
                }
                if let Some(collider) = collider {
                    primitive.insert(collider);
                }
                if has_morphs {
                    primitive.insert(ModelMorphWeights(entity));
                }
            }
            for attachment in node.attachments {
                attachment.spawn(world, entity);
            }
        }
        let animation_root = self
            .animation_root
            .and_then(|id| by_id.get(&id))
            .copied()
            .unwrap_or(root);
        (
            ModelInstance3d {
                roots,
                nodes: objects,
                by_id,
                animation_root,
            },
            self.animations,
        )
    }
}

fn resident_link<T: Asset + Clone>(
    world: &mut World,
    snapshot: &mut AssetSnapshot,
    cache: &mut HashMap<AssetProductRef, Arc<T>>,
    reference: AssetProductRef,
) -> Result<Arc<T>, ModelSceneError> {
    let value = match cache.entry(reference) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            let handle = snapshot.link(world, reference)?;
            entry.insert(share(world, handle)?)
        }
    };
    Ok(Arc::clone(value))
}

fn prepare_material(
    world: &mut World,
    assets: &mut AssetSnapshot,
    material: Arc<Material3dAsset>,
    anisotropy: Option<nara_asset::image::AnisotropyClamp>,
) -> Result<Arc<Material3dAsset>, ModelSceneError> {
    for (image, _) in material.dependencies() {
        assets.link::<ImageAsset>(world, image)?;
    }
    if let Some(anisotropy) = anisotropy
        && material.descriptor().base_color_texture.is_some()
    {
        let mut descriptor = material.descriptor().clone();
        if let Some(base) = descriptor.base_color_texture.as_mut() {
            base.sampler.anisotropy_clamp = anisotropy;
        }
        return Ok(Arc::new(Material3dAsset::new(descriptor)?));
    }
    Ok(material)
}

enum Attachment {
    Camera(Camera3d),
    Directional(DirectionalLight),
    Point(PointLight),
    Spot(SpotLight),
}

struct LocalAttachment {
    name: Option<String>,
    pose: Transform3d,
    attachment: Attachment,
}

impl LocalAttachment {
    fn camera(
        node: EntityUuid,
        camera: &ModelCamera,
        enabled: bool,
    ) -> Result<Self, ModelSceneError> {
        let (projection, aspect_ratio) = match camera.projection {
            ModelCameraProjection::Perspective {
                vertical_fov,
                aspect_ratio,
                near,
                far,
            } => (
                Projection3d::Perspective {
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
                Projection3d::Orthographic {
                    viewport_height: half_height * 2.0,
                    near,
                    far,
                },
                Some(half_width / half_height),
            ),
        };
        Ok(Self {
            name: camera.name.clone(),
            pose: attachment_pose(node, camera.local_axes)?,
            attachment: Attachment::Camera(Camera3d {
                enabled,
                projection,
                aspect_ratio,
                ..Default::default()
            }),
        })
    }

    fn light(node: EntityUuid, light: &ModelLight, shadows: bool) -> Result<Self, ModelSceneError> {
        let [r, g, b] = light.color.to_array();
        let color = Color::rgb(r, g, b);
        let intensity = light.intensity;
        let attachment = match light.kind {
            ModelLightKind::Directional => Attachment::Directional(DirectionalLight {
                color,
                intensity,
                shadows_enabled: shadows,
            }),
            ModelLightKind::Point { range } => Attachment::Point(PointLight {
                color,
                intensity,
                range: range.unwrap_or(f32::MAX),
                shadows_enabled: shadows && range.is_some(),
            }),
            ModelLightKind::Spot {
                range,
                inner_angle,
                outer_angle,
            } => Attachment::Spot(SpotLight {
                color,
                intensity,
                range: range.unwrap_or(f32::MAX),
                inner_angle,
                outer_angle,
                shadows_enabled: shadows && range.is_some(),
            }),
        };
        Ok(Self {
            name: light.name.clone(),
            pose: attachment_pose(node, light.local_axes)?,
            attachment,
        })
    }

    fn spawn(self, world: &mut World, parent: Entity) {
        let mut child = world.spawn((self.pose, ChildOf(parent)));
        if let Some(name) = self.name {
            child.insert(Name::new(name));
        }
        match self.attachment {
            Attachment::Camera(camera) => {
                child.insert(camera);
            }
            Attachment::Directional(light) => {
                child.insert(light);
            }
            Attachment::Point(light) => {
                child.insert(light);
            }
            Attachment::Spot(light) => {
                child.insert(light);
            }
        }
    }
}

fn attachment_pose(node: EntityUuid, axes: ModelLocalAxes) -> Result<Transform3d, ModelSceneError> {
    let basis = Mat3::from_cols(axes.right, axes.up, -axes.forward);
    Transform3d::try_from_affine(Affine3A::from_mat3_translation(basis, Vec3::ZERO))
        .ok_or(ModelSceneError::LocalTransform(node))
}
