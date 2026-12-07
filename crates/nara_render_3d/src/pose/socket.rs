use std::collections::{BTreeMap, BTreeSet};

use nara_core::Affine3A;
use nara_ecs::{Component, DetectChangesMut, Entity, Mut, World, bevy_ecs::error::BevyError};
use nara_scene::spatial::{Children, GlobalTransform3d, Transform3d, Visibility};

use crate::MeshSkin3d;

use super::{PoseState, hierarchy_path, math, parent_affine, propagate};

/// A direct joint handle, or a name scoped to a live skin or model instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoneSocketTarget {
    Entity(Entity),
    Named {
        skeleton_entity: Entity,
        bone_name: String,
    },
}

/// Attaches this entity and its hierarchy to a joint after animation and IK. Named bindings are
/// resolved against the current skin hierarchy every frame, including after model replacement.
#[derive(Component, Clone, Debug, PartialEq)]
#[require(Transform3d)]
pub struct BoneSocket {
    pub target: BoneSocketTarget,
    pub local_offset: Transform3d,
    /// Include the bone's affine scale and shear. When false, use an orthonormal bone basis.
    pub inherit_scale: bool,
    /// Temporarily override local visibility while the binding is invalid. The previous policy
    /// is restored on resolution, disabling this option, or removing the socket.
    pub hide_when_unresolved: bool,
}

impl BoneSocket {
    #[must_use]
    pub fn new(target: BoneSocketTarget) -> Self {
        Self {
            target,
            local_offset: Transform3d::IDENTITY,
            inherit_scale: false,
            hide_when_unresolved: true,
        }
    }
}

impl Default for BoneSocket {
    fn default() -> Self {
        Self::new(BoneSocketTarget::Entity(Entity::PLACEHOLDER))
    }
}

pub(super) struct PreparedSocket {
    entity: Entity,
    joint: Option<Entity>,
    dependencies: BTreeSet<Entity>,
}

fn resolve_target(world: &World, target: &BoneSocketTarget) -> Option<Entity> {
    match target {
        BoneSocketTarget::Entity(entity) => Some(*entity),
        BoneSocketTarget::Named {
            skeleton_entity,
            bone_name,
        } => named_joint(world, *skeleton_entity, bone_name),
    }
}

fn named_joint(world: &World, root: Entity, name: &str) -> Option<Entity> {
    // Prefer an explicit skin on the requested entity. Several primitives of a model can
    // share a joint palette; matches to the same live entity count only once.
    if let Some(skin) = world.get::<MeshSkin3d>(root) {
        let mut matches = skin.joints_named(name);
        if let Some(joint) = matches.next() {
            return matches.all(|other| other == joint).then_some(joint);
        }
    }
    let mut found = None;
    let mut pending = vec![root];
    let mut visited = BTreeSet::new();
    while let Some(entity) = pending.pop() {
        if !visited.insert(entity) {
            continue;
        }
        if let Some(skin) = world.get::<MeshSkin3d>(entity) {
            for joint in skin.joints_named(name) {
                if world.get::<GlobalTransform3d>(joint).is_none() {
                    continue;
                }
                if found.is_some_and(|other| other != joint) {
                    return None;
                }
                found = Some(joint);
            }
        }
        if let Some(children) = world.get::<Children>(entity) {
            pending.extend(children.iter().copied());
        }
    }
    found
}

pub(super) fn prepare_sockets(world: &mut World) -> Vec<PreparedSocket> {
    let sockets: BTreeMap<_, _> = world.query::<(Entity, &BoneSocket)>().iter(world).collect();
    sockets
        .iter()
        .map(|(&entity, socket)| {
            let mut dependencies = BTreeSet::new();
            let path = hierarchy_path(world, entity);
            if let Some(path) = &path {
                dependencies.extend(
                    path.iter()
                        .skip(1)
                        .filter(|ancestor| sockets.contains_key(ancestor))
                        .copied(),
                );
            }
            let joint = path
                .and_then(|_| resolve_target(world, &socket.target))
                .and_then(|joint| {
                    let path = hierarchy_path(world, joint)?;
                    if path.contains(&entity) || world.get::<GlobalTransform3d>(joint).is_none() {
                        return None;
                    }
                    dependencies.extend(
                        path.into_iter()
                            .filter(|ancestor| sockets.contains_key(ancestor)),
                    );
                    Some(joint)
                });
            PreparedSocket {
                entity,
                joint,
                dependencies,
            }
        })
        .collect()
}

pub(super) fn sync_sockets(world: &mut World) -> Result<(), BevyError> {
    world.resource_scope(|world, mut state: Mut<PoseState>| {
        let mut pending = std::mem::take(&mut state.sockets);
        let mut waiting: BTreeSet<_> = pending.iter().map(|socket| socket.entity).collect();
        let removed: Vec<_> = state
            .hidden_sockets
            .keys()
            .copied()
            .filter(|entity| !waiting.contains(entity))
            .collect();
        let mut changed = false;
        for entity in removed {
            changed |= update_visibility(world, &mut state.hidden_sockets, entity, false);
        }
        if changed {
            propagate(world)?;
        }
        while !pending.is_empty() {
            let count = pending.len();
            let mut deferred = Vec::new();
            for socket in pending {
                if socket
                    .dependencies
                    .iter()
                    .any(|entity| waiting.contains(entity))
                {
                    deferred.push(socket);
                    continue;
                }
                sync_socket(world, &mut state.hidden_sockets, &socket)?;
                waiting.remove(&socket.entity);
            }
            if deferred.len() == count {
                // Socket target dependencies can form a cycle even when ChildOf is acyclic.
                // Keep the prior transforms and treat the remaining bindings as unresolved.
                for mut socket in deferred {
                    socket.joint = None;
                    sync_socket(world, &mut state.hidden_sockets, &socket)?;
                }
                break;
            }
            pending = deferred;
        }
        Ok(())
    })
}

fn sync_socket(
    world: &mut World,
    hidden: &mut BTreeMap<Entity, Option<Visibility>>,
    prepared: &PreparedSocket,
) -> Result<(), BevyError> {
    let entity = prepared.entity;
    let Some(socket) = world.get::<BoneSocket>(entity) else {
        if update_visibility(world, hidden, entity, false) {
            propagate(world)?;
        }
        return Ok(());
    };
    let local = prepared
        .joint
        .and_then(|joint| socket_transform(world, entity, joint, socket));
    let hide = local.is_none() && socket.hide_when_unresolved;
    let mut changed = update_visibility(world, hidden, entity, hide);
    if let Some(local) = local
        && let Some(mut transform) = world.get_mut::<Transform3d>(entity)
    {
        changed |= transform.set_if_neq(local);
    }
    if changed {
        propagate(world)?;
    }
    Ok(())
}

fn socket_transform(
    world: &World,
    entity: Entity,
    joint: Entity,
    socket: &BoneSocket,
) -> Option<Transform3d> {
    let mut bone = world.get::<GlobalTransform3d>(joint)?.affine();
    let parent = parent_affine(world, entity)?;
    if !bone.is_finite() || !math::invertible(parent) || !socket.local_offset.rotation.is_finite() {
        return None;
    }
    if !socket.inherit_scale {
        bone = Affine3A::from_rotation_translation(math::rotation(bone)?, bone.translation.into());
    }
    let desired_world = bone.as_daffine3() * socket.local_offset.affine().as_daffine3();
    let local = parent.as_daffine3().inverse() * desired_world;
    math::local_transform(local.as_affine3a())
}

fn update_visibility(
    world: &mut World,
    hidden: &mut BTreeMap<Entity, Option<Visibility>>,
    entity: Entity,
    hide: bool,
) -> bool {
    let Ok(mut entity_mut) = world.get_entity_mut(entity) else {
        hidden.remove(&entity);
        return false;
    };
    let visibility = entity_mut.get::<Visibility>().copied();
    if hide {
        let previous = hidden.entry(entity).or_insert(visibility);
        if visibility != Some(Visibility::Hidden) {
            *previous = visibility;
            entity_mut.insert(Visibility::Hidden);
            return true;
        }
    } else if let Some(previous) = hidden.remove(&entity)
        && visibility == Some(Visibility::Hidden)
        && previous != visibility
    {
        if let Some(previous) = previous {
            entity_mut.insert(previous);
        } else {
            entity_mut.remove::<Visibility>();
        }
        return true;
    }
    false
}
