use std::collections::BTreeMap;

use nara_core::{Affine3A, Mat3, Quat, Vec3, try_decompose_affine_trs};
use nara_ecs::{
    DetectChanges, DetectChangesMut, Disabled, Entity, World, bevy_ecs::change_detection::Tick,
    error::BevyError,
};
use nara_scene::spatial::{
    ChildOf, Children, DAffine3, GlobalTransform, SpatialAffineOverride, Transform, Visibility,
    propagate_dirty_entities,
};

use crate::{MeshSkin3d, ModelInstance3d};

use super::{PoseState, hierarchy_into, hierarchy_path, parent_affine};

use crate::{BoneSocket, BoneSocketTarget};

pub(super) fn invertible(affine: Affine3A) -> bool {
    affine.is_finite() && affine.as_daffine3().matrix3.determinant() != 0.0
}

pub(super) fn extract_rotation(affine: Affine3A) -> Option<Quat> {
    if let Some((_, rotation, _)) = try_decompose_affine_trs(affine) {
        return Some(rotation);
    }
    if !invertible(affine) {
        return None;
    }
    let basis = affine.as_daffine3().matrix3;
    let mut x = basis.x_axis.try_normalize()?;
    if basis.determinant() < 0.0 {
        x = -x;
    }
    let y = (basis.y_axis - x * x.dot(basis.y_axis)).try_normalize()?;
    let z = x.cross(y);
    Some(Quat::from_mat3(&Mat3::from_cols(x.as_vec3(), y.as_vec3(), z.as_vec3())).normalize())
}

fn local_transform_from_affine(affine: Affine3A) -> Option<Transform> {
    if let Some(transform) = Transform::try_from_affine(affine) {
        return Some(transform);
    }
    let rotation = extract_rotation(affine)?;
    let basis = Mat3::from_quat(rotation).as_dmat3();
    let matrix = affine.as_daffine3().matrix3;
    let scale = Vec3::new(
        basis.x_axis.dot(matrix.x_axis) as f32,
        basis.y_axis.dot(matrix.y_axis) as f32,
        basis.z_axis.dot(matrix.z_axis) as f32,
    );
    let transform = Transform {
        translation: affine.translation.into(),
        rotation,
        scale,
    };
    transform.affine().is_finite().then_some(transform)
}

pub(super) fn owns_pose(world: &World, entity: Entity) -> bool {
    world.get::<BoneSocket>(entity).is_some() && world.get::<Disabled>(entity).is_none()
}

pub(super) fn resolve_target(world: &World, owner: Entity, socket: &BoneSocket) -> Option<Entity> {
    let joint = match &socket.target {
        BoneSocketTarget::Entity(entity) => entity.resolve(world, owner),
        BoneSocketTarget::Named {
            skeleton_entity,
            bone_name,
        } => named_joint(world, skeleton_entity.resolve(world, owner)?, bone_name),
    }?;
    valid_joint(world, joint).then_some(joint)
}

fn valid_joint(world: &World, joint: Entity) -> bool {
    world
        .get::<GlobalTransform>(joint)
        .is_some_and(|global| global.affine().is_finite())
        && hierarchy_path(world, joint).is_some()
}

fn named_joint(world: &World, root: Entity, name: &str) -> Option<Entity> {
    let live_matches = |skin: &MeshSkin3d| {
        skin.joints_named(name)
            .filter(|&joint| valid_joint(world, joint))
            .collect::<Vec<_>>()
    };
    // An explicit skin takes precedence when it has a live match. Model tables contain the
    // instance's authored nodes and draws, excluding independently mounted child models.
    if let Some(skin) = world.get::<MeshSkin3d>(root) {
        let matches = live_matches(skin);
        if let Some(&joint) = matches.first() {
            return matches
                .into_iter()
                .all(|other| other == joint)
                .then_some(joint);
        }
    }
    if let Some(model) = world.get::<ModelInstance3d>(root) {
        return unique_match(
            model
                .skin_entities()
                .filter_map(|entity| world.get::<MeshSkin3d>(entity))
                .flat_map(live_matches),
        );
    }
    // A skeleton may also be a plain ECS hierarchy containing its skins and mounted models.
    let mut pending = vec![root];
    let mut visited = std::collections::BTreeSet::new();
    let mut matches = Vec::new();
    while let Some(entity) = pending.pop() {
        if !visited.insert(entity) {
            continue;
        }
        if let Some(skin) = world.get::<MeshSkin3d>(entity) {
            matches.extend(live_matches(skin));
        }
        if let Some(model) = world.get::<ModelInstance3d>(entity) {
            matches.extend(
                model
                    .skin_entities()
                    .filter_map(|owned| world.get::<MeshSkin3d>(owned))
                    .flat_map(live_matches),
            );
        } else if let Some(children) = world.get::<Children>(entity) {
            pending.extend(children.iter().copied());
        }
    }
    unique_match(matches.into_iter())
}

fn unique_match(mut matches: impl Iterator<Item = Entity>) -> Option<Entity> {
    let joint = matches.next()?;
    matches.all(|other| other == joint).then_some(joint)
}

#[derive(Default)]
pub(super) struct SocketPoses {
    owned: BTreeMap<Entity, Option<(SpatialAffineOverride, Tick)>>,
}

impl SocketPoses {
    pub(super) fn resolved(&self, entity: Entity) -> bool {
        self.owned.contains_key(&entity)
    }

    pub(super) fn entities(&self) -> impl Iterator<Item = Entity> + '_ {
        self.owned.keys().copied()
    }

    pub(super) fn reset(&mut self, world: &mut World) -> bool {
        let mut changed = false;
        for (entity, exact) in std::mem::take(&mut self.owned) {
            if let Some(exact) = exact {
                changed |= remove_owned_override(world, entity, exact);
            }
        }
        changed
    }

    pub(super) fn clear(&mut self, world: &mut World, entity: Entity) -> bool {
        self.owned
            .remove(&entity)
            .flatten()
            .is_some_and(|exact| remove_owned_override(world, entity, exact))
    }
}

fn remove_owned_override(
    world: &mut World,
    entity: Entity,
    (mut owned, written_at): (SpatialAffineOverride, Tick),
) -> bool {
    let Some(current) = world
        .get_entity(entity)
        .ok()
        .and_then(|row| row.get_ref::<SpatialAffineOverride>())
    else {
        return false;
    };
    if *current != owned
        && let Some(event) = world.get_resource::<nara_scene::WorldOriginRebaseEvent>()
    {
        owned.0.translation -= event.delta.as_dvec3();
    } else if current.last_changed() != written_at {
        return false;
    }
    *current == owned
        && world
            .entity_mut(entity)
            .take::<SpatialAffineOverride>()
            .is_some()
}

pub(super) fn double_trs(local: Transform) -> DAffine3 {
    DAffine3::from_scale_rotation_translation(
        local.scale.as_dvec3(),
        local.orientation().as_dquat().normalize(),
        local.translation.as_dvec3(),
    )
}

pub(super) fn affine_in_path(world: &World, path: &[Entity]) -> DAffine3 {
    let mut pose = None;
    for (index, &node) in path.iter().enumerate().rev() {
        let Some(local) = world.get::<Transform>(node) else {
            continue;
        };
        let parent = pose.unwrap_or(DAffine3::IDENTITY);
        pose = Some(
            if let Some(exact) = world.get::<SpatialAffineOverride>(node) {
                let published_parent = path[index + 1..]
                    .iter()
                    .find_map(|&entity| world.get::<GlobalTransform>(entity));
                published_parent.map_or(parent, |parent| parent.affine().as_daffine3()) * exact.0
            } else {
                parent * double_trs(*local)
            },
        );
    }
    pose.unwrap_or_else(|| {
        path.first()
            .and_then(|&node| world.get::<GlobalTransform>(node))
            .map_or(DAffine3::IDENTITY, |pose| pose.affine().as_daffine3())
    })
}

pub(super) fn world_affine(
    world: &World,
    entity: Entity,
    scratch: &mut Vec<Entity>,
) -> Option<DAffine3> {
    if !hierarchy_into(world, entity, scratch) {
        return None;
    }
    let affine = affine_in_path(world, scratch);
    affine.is_finite().then_some(affine)
}

pub(super) fn precise_point(
    world: &World,
    entity: Entity,
    local_point: Vec3,
    scratch: &mut Vec<Entity>,
) -> Option<[f64; 3]> {
    let point = world_affine(world, entity, scratch)?.transform_point3(local_point.as_dvec3());
    point.is_finite().then_some(point.to_array())
}

pub(super) fn valid_inputs(world: &World, entity: Entity, joint: Entity) -> bool {
    let mut path = Vec::new();
    valid_joint(world, joint)
        && world_affine(world, joint, &mut path).is_some()
        && world.get::<ChildOf>(entity).is_none_or(|parent| {
            world_affine(world, parent.parent(), &mut path)
                .is_some_and(|pose| pose.matrix3.determinant() != 0.0)
        })
        && world.get::<BoneSocket>(entity).is_some_and(|socket| {
            socket.local_offset.rotation.is_finite() && socket.local_offset.affine().is_finite()
        })
}

pub(super) fn sync_socket(
    world: &mut World,
    state: &mut PoseState,
    entity: Entity,
    joint: Option<Entity>,
) -> Result<(), BevyError> {
    let solved = world.get::<BoneSocket>(entity).and_then(|socket| {
        let joint = joint?;
        let published = world.get::<GlobalTransform>(joint)?.affine();
        let mut bone = world_affine(world, joint, &mut Vec::new())?;
        let parent = parent_affine(world, entity)?;
        if !invertible(parent) || !socket.local_offset.rotation.is_finite() {
            return None;
        }
        if !socket.inherit_scale {
            let rotation = extract_rotation(published)?.as_dquat().normalize();
            bone = DAffine3::from_rotation_translation(rotation, bone.translation);
        }
        let desired_world = bone * double_trs(socket.local_offset);
        let exact = parent.as_daffine3().inverse() * desired_world;
        let local = local_transform_from_affine(exact.as_affine3a())?;
        Some((local, SpatialAffineOverride(exact)))
    });
    let hide = solved.is_none()
        && world
            .get::<BoneSocket>(entity)
            .is_some_and(|socket| socket.hide_when_unresolved);
    let mut changed = update_visibility(world, &mut state.hidden_sockets, entity, hide);
    if let Some((local, exact)) = solved {
        if let Some(mut transform) = world.get_mut::<Transform>(entity) {
            changed |= transform.set_if_neq(local);
        }
        if world.get::<SpatialAffineOverride>(entity) != Some(&exact) {
            world.entity_mut(entity).insert(exact);
            changed = true;
            if let Some(written) = world.entity(entity).get_ref::<SpatialAffineOverride>() {
                state
                    .socket_poses
                    .owned
                    .insert(entity, Some((exact, written.last_changed())));
                world.increment_change_tick();
            }
        } else {
            let current_tick = world
                .entity(entity)
                .get_ref::<SpatialAffineOverride>()
                .map(|r| r.last_changed());
            let next = match state.socket_poses.owned.get(&entity).copied().flatten() {
                Some((_, written_at)) if current_tick == Some(written_at) => {
                    Some((exact, written_at))
                }
                _ => None,
            };
            state.socket_poses.owned.insert(entity, next);
        }
    } else {
        changed |= state.socket_poses.clear(world, entity);
    }
    if changed {
        // Other sockets and IK constraints can depend on this socket in the same solve.
        propagate_dirty_entities(world, &[entity])?;
    }
    Ok(())
}

pub(super) struct HiddenSocket {
    previous: Option<Visibility>,
    written_at: Tick,
}

pub(super) fn update_visibility(
    world: &mut World,
    hidden: &mut BTreeMap<Entity, HiddenSocket>,
    entity: Entity,
    hide: bool,
) -> bool {
    let Ok(mut entity_mut) = world.get_entity_mut(entity) else {
        hidden.remove(&entity);
        return false;
    };
    let visibility = entity_mut.get_ref::<Visibility>();
    if hide {
        if visibility.as_deref() == Some(&Visibility::Hidden) {
            return false;
        }
        let previous = visibility.as_deref().copied();
        entity_mut.insert(Visibility::Hidden);
        if let Some(written) = entity_mut.get_ref::<Visibility>() {
            hidden.insert(
                entity,
                HiddenSocket {
                    previous,
                    written_at: written.last_changed(),
                },
            );
        }
        // Reserve a distinct tick for subsequent gameplay writes, even outside a schedule.
        world.increment_change_tick();
        return true;
    }
    if let Some(saved) = hidden.remove(&entity)
        && visibility.is_some_and(|current| {
            *current == Visibility::Hidden && current.last_changed() == saved.written_at
        })
    {
        if let Some(previous) = saved.previous {
            entity_mut.insert(previous);
        } else {
            entity_mut.remove::<Visibility>();
        }
        return true;
    }
    false
}
