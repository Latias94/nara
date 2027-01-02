use std::{
    collections::{BTreeMap, HashMap, hash_map::Entry},
    sync::Arc,
};

use nara_animation::{
    CompiledSceneSkeleton, CompiledSkinLayout, MeshSkin3d, ModelInstance3d, PoseDatabaseAsset,
    PropertyAnimationClip, SkeletalClipAsset,
};
use nara_asset::{
    Asset, AssetProductRef,
    model::{
        CharacterRigAsset, Material3dAsset, MeshAsset, ModelCamera, ModelCameraProjection,
        ModelClipKind, ModelLight, ModelLightKind, ModelLocalAxes, SkeletonAsset,
    },
};
use nara_core::{Color, EntityUuid};
use nara_ecs::{DetectChanges, Entity, World};
use nara_scene::{
    Name,
    components::{DirectionalLight, MeshCollider3d, MeshColliderMode, PointLight, SpotLight},
    spatial::{ChildOf, MorphWeights3d, Transform},
};

use nara_render_data::{Camera, CameraProjection, RenderLayers};

use crate::{LodGroup3d, LodLevel3d, Mesh3d, NotShadowCaster, NotShadowReceiver, StandardMaterial};

use super::{
    ModelAnimations, ModelCamera3d, ModelCameraInstantiator3d, ModelCharacterRig3d,
    ModelMorphWeights, ModelNode3d, ModelScene3d, ModelSceneError, ModelSkeletalClips3d,
    ModelTypedClipHandle, PropagatedEntity, RootRenderProperties,
    assets::{linked_handle, share},
};

struct Primitive {
    mesh: Arc<MeshAsset>,
    material: Arc<Material3dAsset>,
    lod: Option<LodGroup3d>,
}

struct PreparedSkin {
    skeleton: Arc<SkeletonAsset>,
    joints: Vec<u32>,
    compiled_layout: Option<Arc<CompiledSkinLayout>>,
}

struct Node {
    id: EntityUuid,
    name: String,
    parent: Option<usize>,
    pose: Transform,
    primitives: Vec<Primitive>,
    skin: Option<PreparedSkin>,
    weights: Option<MorphWeights3d>,
    attachments: Vec<LocalAttachment>,
}

pub(super) struct PreparedModel {
    pub(super) source: Arc<super::ModelAsset>,
    pub(super) explicit_springs: bool,
    nodes: Vec<Node>,
    animations: ModelAnimations,
    character_rig: Option<ModelCharacterRig3d>,
    skeletal_clips: Option<ModelSkeletalClips3d>,
    scene_pose_layout: Option<Arc<CompiledSkinLayout>>,
    animation_root: Option<EntityUuid>,
    collider: Option<MeshColliderMode>,
}

pub(super) struct SpawnedModel {
    pub(super) instance: ModelInstance3d,
    pub(super) animations: ModelAnimations,
    pub(super) character_rig: Option<ModelCharacterRig3d>,
    pub(super) skeletal_clips: Option<ModelSkeletalClips3d>,
    pub(super) scene_pose_layout: Option<Arc<CompiledSkinLayout>>,
    pub(super) root_properties: RootRenderProperties,
    pub(super) propagated: Vec<PropagatedEntity>,
}

impl PreparedModel {
    pub(super) fn prepare(
        world: &mut World,
        request: &ModelScene3d,
    ) -> Result<Self, ModelSceneError> {
        let source = share(world, request.model)?;
        let overrides = &request.overrides;
        let animations = source
            .animation_clips()
            .iter()
            .copied()
            .map(|reference| {
                Ok((
                    reference,
                    linked_handle::<PropertyAnimationClip>(world, reference)?,
                ))
            })
            .collect::<Result<Arc<[_]>, ModelSceneError>>()?;
        let mut explicit_springs = false;
        let character_rig = source
            .character_rig()
            .map(|reference| {
                let handle = linked_handle::<CharacterRigAsset>(world, reference)?;
                let rig = share(world, handle)?;
                rig.validate_against_model(&source).map_err(|source| {
                    ModelSceneError::CharacterRig {
                        product: reference,
                        source,
                    }
                })?;
                explicit_springs = rig
                    .spring_bone
                    .as_ref()
                    .is_some_and(|spring| !spring.springs.is_empty());
                Ok::<_, ModelSceneError>(ModelCharacterRig3d(handle))
            })
            .transpose()?;
        let skeletal_clips = (!source.typed_clips().is_empty())
            .then(|| {
                let mut pose_database_hot_clips = Vec::new();
                let entries = source
                    .typed_clips()
                    .iter()
                    .copied()
                    .map(|clip| {
                        let handle = match clip.kind {
                            ModelClipKind::PropertyAnimation => {
                                ModelTypedClipHandle::PropertyAnimation(linked_handle::<
                                    PropertyAnimationClip,
                                >(
                                    world, clip.product
                                )?)
                            }
                            ModelClipKind::SkeletalClip => {
                                ModelTypedClipHandle::SkeletalClip(linked_handle::<
                                    SkeletalClipAsset,
                                >(
                                    world, clip.product
                                )?)
                            }
                            ModelClipKind::PoseDatabase => {
                                let db_handle =
                                    linked_handle::<PoseDatabaseAsset>(world, clip.product)?;
                                let db = share(world, db_handle)?;
                                let hot_refs = db.hot_clips();
                                if hot_refs.len() != db.clip_count() as usize {
                                    return Err(ModelSceneError::PoseDatabase {
                                        product: clip.product,
                                        message: format!(
                                            "pose database declares {} clips but embeds {} hot clip references",
                                            db.clip_count(),
                                            hot_refs.len()
                                        ),
                                    });
                                }
                                let mut hot_handles = Vec::with_capacity(hot_refs.len());
                                for (clip_id, &hot_ref) in hot_refs.iter().enumerate() {
                                    let hot_handle =
                                        linked_handle::<SkeletalClipAsset>(world, hot_ref)?;
                                    let hot_clip = share(world, hot_handle)?;
                                    db.validate_hot_clip(clip_id as u32, &hot_clip).map_err(
                                        |_| ModelSceneError::PoseDatabase {
                                            product: clip.product,
                                            message: format!(
                                                "hot fallback clip {clip_id} ({hot_ref}) does not match PDB0 header"
                                            ),
                                        },
                                    )?;
                                    hot_handles.push(hot_handle);
                                }
                                pose_database_hot_clips.push((
                                    clip.product,
                                    db_handle,
                                    hot_handles.into(),
                                ));
                                ModelTypedClipHandle::PoseDatabase(db_handle)
                            }
                        };
                        Ok((clip.product, handle))
                    })
                    .collect::<Result<Arc<[_]>, ModelSceneError>>()?;
                Ok::<_, ModelSceneError>(ModelSkeletalClips3d {
                    entries,
                    pose_database_hot_clips: pose_database_hot_clips.into(),
                })
            })
            .transpose()?;
        let default_material = Arc::new(Material3dAsset::default());
        let forced_material = overrides
            .material
            .map(|handle| {
                let material = share(world, handle)?;
                prepare_material(material, overrides.albedo_anisotropy)
            })
            .transpose()?;
        let mut material_cache = HashMap::<_, Arc<Material3dAsset>>::new();
        let mut meshes = HashMap::<_, Arc<MeshAsset>>::new();
        let mut skeletons = HashMap::<_, Arc<SkeletonAsset>>::new();
        let has_skins = source.nodes().iter().any(|row| row.skin.is_some());
        let has_skeletal_clips = source.typed_clips().iter().any(|clip| {
            matches!(
                clip.kind,
                ModelClipKind::SkeletalClip | ModelClipKind::PoseDatabase
            )
        });
        let shared_scene_skeleton = (has_skins || has_skeletal_clips)
            .then(|| CompiledSceneSkeleton::try_from_model(&source).map(Arc::new))
            .flatten();
        let mut nodes = Vec::with_capacity(source.nodes().len());
        for row in source.nodes() {
            let pose = Transform::try_from_affine(row.local_transform)
                .ok_or(ModelSceneError::LocalTransform(row.id))?;
            let skin = if let Some(skin) = &row.skin {
                let skeleton = resident_link(world, &mut skeletons, skin.skeleton)?;
                if skeleton.joints().len() != skin.joints.len() {
                    return Err(nara_animation::MeshSkinError::JointCount {
                        expected: skeleton.joints().len(),
                        actual: skin.joints.len(),
                    }
                    .into());
                }
                let compiled_layout = shared_scene_skeleton
                    .as_ref()
                    .and_then(|shared| {
                        CompiledSkinLayout::from_shared_scene_skeleton(
                            Arc::clone(shared),
                            &skin.joints,
                            &skeleton,
                        )
                    })
                    .map(Arc::new);
                Some(PreparedSkin {
                    skeleton,
                    joints: skin.joints.clone(),
                    compiled_layout,
                })
            } else {
                None
            };
            let mut primitives = Vec::with_capacity(row.primitives.len());
            let mut weights = row.morph_weights.clone();
            for (slot, primitive) in row.primitives.iter().enumerate() {
                let mesh = resident_link(world, &mut meshes, primitive.mesh)?;
                if let Some(skin) = &skin {
                    mesh.validate_skin(&skin.skeleton)?;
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
                let key = super::ModelPrimitiveKey { node: row.id, slot };
                let material = if let Some(&handle) = overrides.primitive_materials.get(&key) {
                    prepare_material(share(world, handle)?, overrides.albedo_anisotropy)?
                } else {
                    match (&forced_material, primitive.material) {
                        (Some(material), _) => Arc::clone(material),
                        (None, None) => Arc::clone(&default_material),
                        (None, Some(reference)) => match material_cache.entry(reference) {
                            Entry::Occupied(cached) => Arc::clone(cached.get()),
                            Entry::Vacant(entry) => {
                                let handle = linked_handle(world, reference)?;
                                let material = share(world, handle)?;
                                Arc::clone(entry.insert(prepare_material(
                                    material,
                                    overrides.albedo_anisotropy,
                                )?))
                            }
                        },
                    }
                };
                let bands = primitive.lods(&source);
                let lod = (skin.is_none() && mesh.morph_targets().is_empty() && !bands.is_empty())
                    .then(|| LodGroup3d {
                        levels: bands
                            .iter()
                            .map(|level| LodLevel3d {
                                mesh: level.mesh.into(),
                                max_distance: level.max_distance,
                                material: None,
                            })
                            .collect(),
                        hysteresis: bands[0].max_distance.unwrap_or_default() * 0.05,
                    });
                primitives.push(Primitive {
                    mesh,
                    material,
                    lod,
                });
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
        let scene_pose_layout = shared_scene_skeleton.map(|shared| {
            // A single skin gives palette-indexed sync a unique meaning. Multiple skins
            // share only the scene DFS and retain their own per-mesh palette mappings.
            let mut layouts = nodes
                .iter()
                .filter_map(|node| node.skin.as_ref()?.compiled_layout.as_ref());
            match (layouts.next(), layouts.next()) {
                (Some(layout), None) => Arc::clone(layout),
                _ => Arc::new(CompiledSkinLayout::from_scene_skeleton_only(shared)),
            }
        });
        Ok(Self {
            source,
            explicit_springs,
            nodes,
            animations: ModelAnimations(animations),
            character_rig,
            skeletal_clips,
            scene_pose_layout,
            animation_root: overrides.animation_root,
            collider: overrides.collider,
        })
    }

    /// Mesh products can keep an ordinal key even when the exporter moves geometry.
    /// Compare the published payloads as well as the model's product references.
    pub(super) fn compare_draws(
        &self,
        world: &World,
        live: &super::OwnedModelHierarchy,
        diff: &mut super::ModelReimportDiff,
    ) {
        use super::{ModelPrimitiveKey, ReimportConflict, TopologyChange};
        // A structural edit can shift both node and draw indices. Match the published
        // primitives by their stable source identity even when rebuilding the hierarchy.
        let draws: HashMap<_, _> = live
            .propagated
            .iter()
            .filter(|e| e.is_primitive)
            .filter_map(|draw| Some((*world.get::<ModelPrimitiveKey>(draw.entity)?, draw.entity)))
            .collect();
        for (index, node) in self.nodes.iter().enumerate() {
            if diff.topology_changes.is_empty()
                && live
                    .nodes
                    .get(index)
                    .and_then(|&entity| world.get::<ModelNode3d>(entity))
                    != Some(&ModelNode3d(node.id))
            {
                diff.topology_changes
                    .push(TopologyChange::NodeProperties(node.id));
            }
            let mut changed = Vec::new();
            for (slot, p) in node.primitives.iter().enumerate() {
                let key = ModelPrimitiveKey {
                    node: node.id,
                    slot,
                };
                let Some(&entity) = draws.get(&key) else {
                    if diff.topology_changes.is_empty() {
                        diff.topology_changes
                            .push(TopologyChange::PrimitiveAdded(key));
                    }
                    continue;
                };
                if slot == 0 {
                    let same_skin = match (&node.skin, world.get::<MeshSkin3d>(entity)) {
                        (None, None) => true,
                        (Some(prepared), Some(skin)) => {
                            prepared.skeleton.as_ref() == skin.skeleton()
                        }
                        _ => false,
                    };
                    if !same_skin {
                        diff.topology_changes.push(TopologyChange::Skin(node.id));
                    }
                }
                let Some(mesh) = world.get::<Mesh3d>(entity).and_then(|m| m.0.inline_asset())
                else {
                    diff.topology_changes.push(TopologyChange::Mesh(key));
                    continue;
                };
                if !Arc::ptr_eq(mesh, &p.mesh) && mesh != &p.mesh {
                    diff.topology_changes.push(TopologyChange::Mesh(key));
                    changed.push((slot, mesh));
                }
            }
            for &(to, _) in &changed {
                if let Some(&(from, _)) = changed
                    .iter()
                    .find(|(from, mesh)| *from != to && **mesh == node.primitives[to].mesh)
                {
                    diff.conflicts.push(ReimportConflict::PrimitiveOrder {
                        node: node.id,
                        from,
                        to,
                    });
                }
            }
        }
    }

    pub(super) fn patch(self, world: &mut World, root: Entity) -> Option<Arc<CompiledSkinLayout>> {
        let draws: Vec<_> = world
            .get::<super::OwnedModelHierarchy>(root)?
            .propagated
            .iter()
            .filter(|e| e.is_primitive)
            .map(|e| e.entity)
            .collect();
        for (draw, primitive) in draws
            .into_iter()
            .zip(self.nodes.into_iter().flat_map(|n| n.primitives))
        {
            if !world
                .get::<StandardMaterial>(draw)
                .and_then(|m| m.0.inline_asset())
                .is_some_and(|m| m == &primitive.material)
            {
                world
                    .entity_mut(draw)
                    .insert(StandardMaterial::from_asset(primitive.material));
            }
        }
        let mut root_entity = world.entity_mut(root);
        root_entity.insert(self.animations);
        if let Some(character_rig) = self.character_rig {
            root_entity.insert(character_rig);
        } else {
            root_entity.remove::<ModelCharacterRig3d>();
        }
        if let Some(skeletal_clips) = self.skeletal_clips {
            root_entity.insert(skeletal_clips);
        } else {
            root_entity.remove::<ModelSkeletalClips3d>();
        }
        self.scene_pose_layout
    }

    pub(super) fn spawn(
        self,
        world: &mut World,
        root: Entity,
    ) -> Result<SpawnedModel, ModelSceneError> {
        let root_properties = RootRenderProperties::from_world(world, root);
        let propagated_layers =
            (root_properties.layers != RenderLayers::DEFAULT).then_some(root_properties.layers);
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
        let by_id: BTreeMap<_, _> = self
            .nodes
            .iter()
            .zip(&objects)
            .map(|(node, &entity)| (node.id, entity))
            .collect();
        let animation_root = self
            .animation_root
            .and_then(|id| by_id.get(&id))
            .copied()
            .unwrap_or(root);
        // Bind all palettes before publishing any parent or primitive relationship.
        let skins = self
            .nodes
            .iter()
            .map(|node| {
                node.skin
                    .as_ref()
                    .map(|prepared| {
                        let joints = prepared
                            .joints
                            .iter()
                            .map(|&index| {
                                objects.get(index as usize).copied().ok_or_else(|| {
                                    ModelSceneError::InvalidSource("joint node out of range".into())
                                })
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        let skin = MeshSkin3d::new(Arc::clone(&prepared.skeleton), joints)?
                            .with_pose_owner(animation_root);
                        Ok::<_, ModelSceneError>(match &prepared.compiled_layout {
                            Some(layout) => skin.with_compiled_layout(Arc::clone(layout))?,
                            None => skin,
                        })
                    })
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>();
        let skins = match skins {
            Ok(skins) => skins,
            Err(error) => {
                for entity in objects {
                    world.despawn(entity);
                }
                return Err(error);
            }
        };
        let mut roots = Vec::new();
        let mut primitives = Vec::new();
        let mut propagated = Vec::new();
        for ((node, &entity), skin) in self.nodes.into_iter().zip(&objects).zip(skins) {
            let parent = node.parent.map_or(root, |parent| objects[parent]);
            if parent == root {
                roots.push(entity);
            }
            let mut object = world.entity_mut(entity);
            object.insert(ChildOf(parent));
            if let Some(weights) = node.weights {
                object.insert(weights);
            }
            for (
                slot,
                Primitive {
                    mesh,
                    material,
                    lod,
                },
            ) in node.primitives.into_iter().enumerate()
            {
                let has_morphs = !mesh.morph_targets().is_empty();
                let collider = self.collider.map(|mode| MeshCollider3d {
                    mode,
                    mesh: Arc::clone(&mesh),
                });
                let mut primitive = world.spawn((
                    super::ModelPrimitiveKey {
                        node: node.id,
                        slot,
                    },
                    Mesh3d::from_mesh(mesh),
                    StandardMaterial::from_asset(material),
                    Transform::IDENTITY,
                    ChildOf(entity),
                ));
                let saved_lod = if let Some(manual) = &root_properties.lod {
                    primitive.insert(manual.clone());
                    lod
                } else {
                    if let Some(group) = lod {
                        primitive.insert(group);
                    }
                    None
                };
                if let Some(settings) = root_properties.settings {
                    primitive.insert(settings);
                }
                if let Some(layers) = propagated_layers {
                    primitive.insert(layers);
                }
                if root_properties.not_shadow_caster {
                    primitive.insert(NotShadowCaster);
                }
                if root_properties.not_shadow_receiver {
                    primitive.insert(NotShadowReceiver);
                }
                if let Some(skin) = &skin {
                    primitive.insert(skin.clone());
                }
                if let Some(collider) = collider {
                    primitive.insert(collider);
                }
                if has_morphs {
                    primitive.insert(ModelMorphWeights(entity));
                }
                let primitive_id = primitive.id();
                primitives.push(primitive_id);
                propagated.push(PropagatedEntity::primitive(
                    primitive_id,
                    propagated_layers,
                    root_properties.not_shadow_caster,
                    root_properties.not_shadow_receiver,
                    primitive
                        .get_ref::<LodGroup3d>()
                        .map(|group| group.last_changed()),
                    saved_lod,
                ));
            }
            for attachment in node.attachments {
                let child = attachment.spawn(world, entity, propagated_layers);
                propagated.push(PropagatedEntity::attachment(child, propagated_layers));
            }
        }
        Ok(SpawnedModel {
            instance: ModelInstance3d::new(roots, objects, primitives, by_id, animation_root),
            animations: self.animations,
            character_rig: self.character_rig,
            skeletal_clips: self.skeletal_clips,
            scene_pose_layout: self.scene_pose_layout,
            root_properties,
            propagated,
        })
    }
}

fn resident_link<T: Asset + Clone>(
    world: &mut World,
    cache: &mut HashMap<AssetProductRef, Arc<T>>,
    reference: AssetProductRef,
) -> Result<Arc<T>, ModelSceneError> {
    let value = match cache.entry(reference) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            let handle = linked_handle(world, reference)?;
            entry.insert(share(world, handle)?)
        }
    };
    Ok(Arc::clone(value))
}

fn prepare_material(
    material: Arc<Material3dAsset>,
    anisotropy: Option<nara_asset::image::AnisotropyClamp>,
) -> Result<Arc<Material3dAsset>, ModelSceneError> {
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
    Camera(ModelCamera3d),
    Directional(DirectionalLight),
    Point(PointLight),
    Spot(SpotLight),
}

struct LocalAttachment {
    name: Option<String>,
    pose: Transform,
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
        Ok(Self {
            name: camera.name.clone(),
            pose: attachment_pose(node, camera.local_axes)?,
            attachment: Attachment::Camera(ModelCamera3d {
                enabled,
                projection,
                aspect_ratio,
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

    fn spawn(self, world: &mut World, parent: Entity, layers: Option<RenderLayers>) -> Entity {
        let install_camera = world
            .get_resource::<ModelCameraInstantiator3d>()
            .map(|camera| camera.0);
        let mut child = world.spawn((self.pose, ChildOf(parent)));
        if let Some(layers) = layers {
            child.insert(layers);
        }
        if let Some(name) = self.name {
            child.insert(Name::new(name));
        }
        match self.attachment {
            Attachment::Camera(camera) => {
                let mut physical = Camera::pbr_3d()
                    .with_enabled(camera.enabled)
                    .with_render_layers(layers.unwrap_or_default());
                physical.projection = camera.projection;
                if let Some(pbr) = physical.pbr_mut() {
                    pbr.aspect_ratio = camera.aspect_ratio;
                }
                child.insert((camera, physical));
                if let Some(install) = install_camera {
                    install(&mut child, camera);
                }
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
        child.id()
    }
}

fn attachment_pose(node: EntityUuid, axes: ModelLocalAxes) -> Result<Transform, ModelSceneError> {
    let (scale, rotation, translation) = axes
        .try_decompose_trs()
        .ok_or(ModelSceneError::LocalTransform(node))?;
    Ok(Transform {
        scale,
        rotation,
        translation,
    })
}
