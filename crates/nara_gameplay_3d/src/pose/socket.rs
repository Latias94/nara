use std::collections::BTreeMap;

use nara_ecs::{
    Component, DetectChanges, DetectChangesMut, Entity, World,
    bevy_ecs::{change_detection::Tick, error::BevyError},
};
use nara_scene::spatial::{
    ChildOf, Children, GlobalTransform3d, Transform3d, Visibility, propagate_spatial_3d,
    register_spatial_3d,
};

use nara_render_3d::{MeshSkin3d, ModelInstance3d};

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

/// Attaches this entity and its hierarchy to a solved joint. Named bindings are resolved against
/// the current skin hierarchy every frame, including after model replacement. The local TRS may
/// approximate a sheared parent-space matrix. The published world pose keeps the exact affine.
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

pub(super) fn resolve_target(world: &World, socket: &BoneSocket) -> Option<Entity> {
    let joint = match &socket.target {
        BoneSocketTarget::Entity(entity) => Some(*entity),
        BoneSocketTarget::Named {
            skeleton_entity,
            bone_name,
        } => named_joint(world, *skeleton_entity, bone_name),
    }?;
    valid_joint(world, joint).then_some(joint)
}

fn valid_joint(world: &World, joint: Entity) -> bool {
    world
        .get::<GlobalTransform3d>(joint)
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
    paths: BTreeMap<Entity, Vec<Transform3d>>,
    spatial: Option<World>,
}

impl SocketPoses {
    pub(super) fn resolved(&self, entity: Entity) -> bool {
        self.paths.contains_key(&entity)
    }

    pub(super) fn reset(&mut self, world: &mut World) -> bool {
        let mut changed = false;
        for (entity, _) in std::mem::take(&mut self.paths) {
            if let Some(mut local) = world.get_mut::<Transform3d>(entity) {
                local.set_changed();
                changed = true;
            }
        }
        changed
    }

    pub(super) fn world_path(&self, world: &World, entity: Entity) -> Option<Vec<Transform3d>> {
        let hierarchy = hierarchy_path(world, entity)?;
        let (mut path, suffix) = hierarchy
            .iter()
            .enumerate()
            .find_map(|(index, entity)| {
                self.paths
                    .get(entity)
                    .map(|path| (path.clone(), &hierarchy[..index]))
            })
            .unwrap_or_else(|| (Vec::new(), hierarchy.as_slice()));
        path.extend(
            suffix
                .iter()
                .rev()
                .filter_map(|&node| world.get::<Transform3d>(node).copied()),
        );
        if path.is_empty()
            && let Some(global) = world.get::<GlobalTransform3d>(entity)
        {
            path.push(global.to_transform()?);
        }
        Some(path)
    }

    pub(super) fn republish_ancestor(
        &mut self,
        world: &mut World,
        changed: Entity,
    ) -> Result<(), BevyError> {
        if !self.paths.is_empty()
            && let Some(path) = hierarchy_path(world, changed)
            && let Some(socket) = path
                .into_iter()
                .find(|entity| self.paths.contains_key(entity))
        {
            self.publish(world, Some(socket))?;
        }
        Ok(())
    }

    pub(super) fn publish(
        &mut self,
        world: &mut World,
        only: Option<Entity>,
    ) -> Result<(), BevyError> {
        if self.paths.is_empty() {
            return Ok(());
        }
        // GlobalTransform3d owns affine construction in nara_scene. Compose the bone's TRS
        // path and attachment branches with that same spatial pass in a private, reusable world.
        // This keeps shear without reparenting live entities or narrowing the path to one TRS.
        let spatial = self.spatial.get_or_insert_with(|| {
            let mut world = World::new();
            register_spatial_3d(&mut world);
            world
        });
        let mut roots = Vec::new();
        let mut outputs = Vec::new();
        let mut pending = Vec::new();
        let paths = match only {
            Some(entity) => self.paths.range(entity..=entity),
            None => self.paths.range(..),
        };
        for (&socket, path) in paths {
            let root = spatial.spawn(Transform3d::IDENTITY).id();
            roots.push(root);
            let end = path.iter().fold(root, |parent, &local| {
                spatial.spawn((local, ChildOf(parent))).id()
            });
            outputs.push((socket, end));
            if let Some(children) = world.get::<Children>(socket) {
                pending.extend(children.iter().map(|&child| (child, end)));
            }
        }
        while let Some((entity, parent)) = pending.pop() {
            // An independently resolved descendant has its own world-space path above.
            if self.paths.contains_key(&entity) {
                continue;
            }
            let current = world.get::<Transform3d>(entity).map_or(parent, |&local| {
                spatial.spawn((local, ChildOf(parent))).id()
            });
            outputs.push((entity, current));
            if let Some(children) = world.get::<Children>(entity) {
                pending.extend(children.iter().map(|&child| (child, current)));
            }
        }
        let result = spatial.run_system_cached(propagate_spatial_3d);
        if result.is_ok() {
            for (entity, composed) in outputs {
                if let Some(&exact) = spatial.get::<GlobalTransform3d>(composed)
                    && let Some(mut global) = world.get_mut::<GlobalTransform3d>(entity)
                {
                    global.set_if_neq(exact);
                }
            }
        }
        for root in roots {
            spatial.despawn(root);
        }
        spatial.clear_trackers();
        result?;
        Ok(())
    }
}

pub(super) fn sync_socket(
    world: &mut World,
    state: &mut PoseState,
    entity: Entity,
    joint: Option<Entity>,
) -> Result<(), BevyError> {
    let solved = world.get::<BoneSocket>(entity).and_then(|socket| {
        let joint = joint?;
        let mut bone = world.get::<GlobalTransform3d>(joint)?.affine();
        let parent = parent_affine(world, entity)?;
        if !bone.is_finite()
            || !math::invertible(parent)
            || !socket.local_offset.rotation.is_finite()
        {
            return None;
        }
        let mut path = if socket.inherit_scale {
            state.socket_poses.world_path(world, joint)?
        } else {
            let rotation = math::rotation(bone)?;
            let pose =
                Transform3d::from_translation(bone.translation.into()).with_rotation(rotation);
            bone = pose.affine();
            vec![pose]
        };
        let desired_world = bone.as_daffine3() * socket.local_offset.affine().as_daffine3();
        let local =
            math::local_transform((parent.as_daffine3().inverse() * desired_world).as_affine3a())?;
        path.push(socket.local_offset);
        Some((local, path))
    });
    let hide = solved.is_none()
        && world
            .get::<BoneSocket>(entity)
            .is_some_and(|socket| socket.hide_when_unresolved);
    let mut changed = update_visibility(world, &mut state.hidden_sockets, entity, hide);
    if let Some((local, path)) = solved
        && let Some(mut transform) = world.get_mut::<Transform3d>(entity)
    {
        changed |= transform.set_if_neq(local);
        state.socket_poses.paths.insert(entity, path);
    }
    if changed {
        propagate(world)?;
    }
    state.socket_poses.republish_ancestor(world, entity)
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
