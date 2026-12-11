use std::sync::Arc;

use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_core::{Affine3A, Mat4};
use nara_ecs::{
    ChildOf, Entity, World,
    bevy_ecs::entity::{EntityHashMap, EntityHashSet},
};
use nara_render_data::{MeshSkin3d, ModelInstance3d, retarget3d::RetargetFrame};
use nara_scene::spatial::Transform3d;

#[derive(Default)]
pub(super) struct ModelRigs {
    models: EntityHashMap<ModelRig>,
    seen: EntityHashSet,
}

impl ModelRigs {
    pub(super) fn begin(&mut self) {
        self.seen.clear();
    }

    pub(super) fn prepare(&mut self, world: &World, entity: Entity) {
        if world.get::<MeshSkin3d>(entity).is_none()
            && let Some(model) = world.get::<ModelInstance3d>(entity)
            && self.seen.insert(entity)
        {
            self.models
                .entry(entity)
                .or_default()
                .update(world, entity, model);
        }
    }

    pub(super) fn finish(&mut self) {
        self.models.retain(|entity, _| self.seen.contains(entity));
    }
}

#[derive(Default)]
struct ModelRig {
    inputs: Vec<MeshSkin3d>,
    combined: Option<MeshSkin3d>,
    parents: EntityHashMap<Option<Entity>>,
}

impl ModelRig {
    fn update(&mut self, world: &World, root: Entity, model: &ModelInstance3d) {
        let skins = || {
            model
                .skin_entities()
                .filter_map(|entity| world.get::<MeshSkin3d>(entity))
        };
        let mut live = skins();
        if self.inputs.iter().all(|input| {
            live.next().is_some_and(|skin| {
                std::ptr::eq(input.skeleton(), skin.skeleton())
                    && std::ptr::eq(input.joints(), skin.joints())
            })
        }) && live.next().is_none()
            && self.parents.iter().all(|(&entity, &parent)| {
                world.get::<ChildOf>(entity).map(ChildOf::parent) == parent
            })
        {
            return;
        }
        self.inputs.clear();
        self.inputs.extend(skins().cloned());
        self.parents.clear();
        self.combined = self.inputs.first().and_then(|first| {
            if self.inputs[1..].iter().all(|skin| {
                first.joints() == skin.joints()
                    && (std::ptr::eq(first.skeleton(), skin.skeleton())
                        || first.skeleton() == skin.skeleton())
            }) {
                Some(first.clone())
            } else {
                combine_palettes(world, root, &self.inputs, &mut self.parents)
            }
        });
    }
}

struct RestJoint<'a, Matrix> {
    entity: Entity,
    joint: &'a SkeletonJoint,
    authored_parent: Option<Entity>,
    rest: Matrix,
}

fn combine_palettes(
    world: &World,
    root: Entity,
    skins: &[MeshSkin3d],
    parents: &mut EntityHashMap<Option<Entity>>,
) -> Option<MeshSkin3d> {
    // Keep the accumulated rest pose in f64 until it has been expressed relative to its
    // immediate parent in the combined rig.
    let rest_matrices = |palette: &[SkeletonJoint]| {
        let mut path = Vec::new();
        let mut rest = vec![None; palette.len()];
        for index in 0..palette.len() {
            let mut cursor = Some(index);
            let mut pose = loop {
                let Some(index) = cursor else {
                    break Mat4::IDENTITY.as_dmat4();
                };
                if let Some(pose) = rest[index] {
                    break pose;
                }
                path.push(index);
                cursor = palette[index].parent.map(|parent| parent as usize);
            };
            for index in path.drain(..).rev() {
                pose *= Mat4::from(palette[index].local_transform).as_dmat4();
                rest[index] = Some(pose);
            }
        }
        rest.into_iter().flatten()
    };
    let mut indices = EntityHashMap::default();
    let mut joints = Vec::new();
    for skin in skins {
        let palette = skin.skeleton().joints();
        let rest = rest_matrices(palette);
        for ((index, &entity), rest) in skin.joints().iter().enumerate().zip(rest) {
            indices.entry(entity).or_insert_with(|| {
                let index_in_rig = joints.len();
                let joint = &palette[index];
                joints.push(RestJoint {
                    entity,
                    joint,
                    authored_parent: joint.parent.map(|parent| skin.joints()[parent as usize]),
                    rest,
                });
                index_in_rig
            });
        }
    }

    let mut visited = EntityHashSet::default();
    let mut palette = Vec::with_capacity(joints.len());
    for rest in &joints {
        // A joint omitted by one skin can be the immediate parent in the combined rig.
        visited.clear();
        let mut cursor = rest.entity;
        let parent = loop {
            if !visited.insert(cursor) {
                return None;
            }
            // A missing edge also invalidates this result when the hierarchy is repaired.
            let parent = world.get::<ChildOf>(cursor).map(ChildOf::parent);
            parents.insert(cursor, parent);
            cursor = parent?;
            if cursor == root {
                break None;
            }
            if let Some(&index) = indices.get(&cursor) {
                break Some(index);
            }
        };
        let local_transform = if rest.authored_parent == parent.map(|index| joints[index].entity) {
            rest.joint.local_transform
        } else {
            let parent_rest = parent.map_or(Mat4::IDENTITY.as_dmat4(), |index| joints[index].rest);
            let local = parent_rest.inverse() * rest.rest;
            Affine3A::from_mat4(local.as_mat4())
        };
        palette.push(SkeletonJoint {
            parent: parent.map(|index| index as u32),
            local_transform,
            ..rest.joint.clone()
        });
    }
    let entities: Vec<_> = joints.into_iter().map(|joint| joint.entity).collect();
    let skeleton = Arc::new(SkeletonAsset::new(palette).ok()?);
    MeshSkin3d::new(skeleton, entities).ok()
}

pub(super) struct Rig<'a> {
    pub(super) skin: &'a MeshSkin3d,
    pub(super) model_root: Option<Entity>,
}

impl<'a> Rig<'a> {
    pub(super) fn resolve(world: &'a World, rigs: &'a ModelRigs, entity: Entity) -> Option<Self> {
        if let Some(skin) = world.get::<MeshSkin3d>(entity) {
            return Some(Self {
                skin,
                model_root: owning_model(world, entity),
            });
        }
        Some(Self {
            skin: rigs.models.get(&entity)?.combined.as_ref()?,
            model_root: Some(entity),
        })
    }

    pub(super) fn relay_frame(
        &self,
        world: &World,
        index: usize,
        reads: &mut Vec<Entity>,
    ) -> Option<RetargetFrame> {
        let binding = &self.skin.skeleton().joints()[index];
        let parent = binding
            .parent
            .map(|parent| self.skin.joints()[parent as usize])
            .or(self.model_root);
        let mut frame = RetargetFrame::IDENTITY;
        let Some(parent) = parent else {
            return Some(frame);
        };
        let joint = self.skin.joints()[index];
        let start = reads.len();
        let mut cursor = world.get::<ChildOf>(joint)?.parent();
        while cursor != parent {
            if cursor == joint || reads[start..].contains(&cursor) {
                return None;
            }
            reads.push(cursor);
            if let Some(local) = world.get::<Transform3d>(cursor) {
                frame = frame.with_parent(*local)?;
            }
            cursor = world.get::<ChildOf>(cursor)?.parent();
        }
        Some(frame)
    }
}

fn owning_model(world: &World, skin: Entity) -> Option<Entity> {
    let mut cursor = Some(skin);
    let mut visited = EntityHashSet::default();
    while let Some(entity) = cursor {
        if !visited.insert(entity) {
            return None;
        }
        if let Some(model) = world.get::<ModelInstance3d>(entity)
            && model.skin_entities().any(|owned| owned == skin)
        {
            return Some(entity);
        }
        cursor = world.get::<ChildOf>(entity).map(ChildOf::parent);
    }
    None
}
