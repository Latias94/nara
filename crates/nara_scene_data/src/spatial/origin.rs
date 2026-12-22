use nara_app::{App, CoreStage, PluginError, run_schedule_respecting_disabled_policy};
use nara_core::Vec3;
use nara_ecs::{
    Allow, Component, Disabled, Entity, Has, IntoScheduleConfigs, Local, Message, Query,
    QueryState, Res, ResMut, Resource, ScheduleLabel, SystemParam, SystemSet, With, World,
    bevy_ecs::entity::{EntityHashMap, EntityHashSet},
    query_including_disabled,
};

use crate::{EntityIdentity, EntityOrderKey};

use super::{
    ChildOf, Children, FloatingOrigin3d, FloatingOriginSettings3d, GlobalTransform,
    SpatialAffineOverride, Transform, WorldOriginOffset3d, has_valid_spatial_ancestry,
    hierarchy_into, propagate_spatial,
};

/// Root marker for a subtree that stays in its own coordinate domain during rebasing.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.OriginExempt",
        version = 1,
        default,
        authoring_initial,
        component_capabilities(scene, inspect, edit)
    )
)]
pub struct OriginExempt;

/// Checks the marker on an entity and its ancestors, including disabled relays.
#[must_use]
pub fn is_origin_exempt(world: &World, entity: Entity) -> bool {
    let parent = |entity| world.get::<ChildOf>(entity).map(ChildOf::parent);
    let mut cursor = Some(entity);
    let mut ahead = cursor;
    while let Some(entity) = cursor {
        if world.get::<OriginExempt>(entity).is_some() {
            return true;
        }
        cursor = parent(entity);
        ahead = ahead.and_then(parent).and_then(parent);
        if cursor.is_some() && cursor == ahead {
            return false;
        }
    }
    false
}

/// Checks live ancestry for an exempt marker below a movable transform.
#[must_use]
pub fn has_valid_origin_domain(world: &World, entity: Entity) -> bool {
    valid_origin_domain(world, entity, &mut Vec::new())
}

fn valid_origin_domain(world: &World, entity: Entity, path: &mut Vec<Entity>) -> bool {
    if !hierarchy_into(world, entity, path) {
        return false;
    }
    let mut movable = false;
    for &entity in path.iter().rev() {
        if world.get::<OriginExempt>(entity).is_some() {
            return !movable;
        }
        movable |= world.get::<Transform>(entity).is_some();
    }
    true
}

/// Runs only on an origin change. Subsystems join [`WorldOriginRebaseSet`] in this schedule
/// and read [`WorldOriginRebaseEvent`] as a resource. ECS global poses have already committed.
/// Query parameters include disabled entities because their coordinates must stay valid when
/// they resume simulation.
#[derive(ScheduleLabel, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorldOriginRebase;

/// The atomic origin barrier in fixed-step finalization and PostUpdate, and the handler set in
/// [`WorldOriginRebase`]. Order pose consumers after this set in their enclosing schedule.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WorldOriginRebaseSet;

/// Republishes attachments after shifted roots have propagated, before capturing displacement.
/// Systems in this set run in the nested origin rebase schedule.
#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OriginRebaseRefreshAttachments;

/// Coordinates change by `-delta`. Velocities, rotations, and local child transforms are invariant.
/// This is also published as a message after every subsystem has committed the new basis.
#[derive(Message, Resource, Clone, Copy, Debug, PartialEq)]
pub struct WorldOriginRebaseEvent {
    pub delta: Vec3,
    pub accumulated_offset: [f64; 3],
    pub generation: u64,
}

/// The published poses immediately before and after the origin shift. Available to handlers in
/// [`WorldOriginRebase`]. Use this for retained positions derived from an entity's hierarchy.
#[derive(Default, Resource)]
pub struct WorldOriginRebasePoses3d {
    translations: EntityHashMap<(Vec3, Vec3)>,
    exempt: EntityHashSet,
}

impl WorldOriginRebasePoses3d {
    /// Moves a cached position by the observed change of the entity's world pose. Keeping the
    /// small residual from the old pose preserves earlier motion without subtracting two large
    /// translations in `f32`. Positions without a corresponding pose move by `default_delta`.
    #[must_use]
    pub fn translate_position(&self, entity: Entity, position: Vec3, default_delta: Vec3) -> Vec3 {
        self.translations.get(&entity).map_or_else(
            || {
                if self.exempt.contains(&entity) {
                    position
                } else {
                    position + default_delta
                }
            },
            |&(before, after)| {
                (position.as_dvec3() - before.as_dvec3() + after.as_dvec3()).as_vec3()
            },
        )
    }

    /// The rounding error of the root's `f32` translation after subtracting `delta`.
    #[must_use]
    pub fn root_translation_rounding(&self, root: Entity, delta: Vec3) -> Vec3 {
        self.translate_position(root, delta, -delta)
    }
}

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    app.include_disabled_entities_in_schedule(WorldOriginRebase)?
        .init_resource::<WorldOriginOffset3d>()?
        .init_resource::<FloatingOriginSettings3d>()?
        .init_resource::<WorldOriginRebasePoses3d>()?
        .add_message::<WorldOriginRebaseEvent>()?
        .configure_sets(
            WorldOriginRebase,
            OriginRebaseRefreshAttachments.before(WorldOriginRebaseSet),
        )?
        .add_systems(
            WorldOriginRebase,
            (
                (shift_roots, propagate_spatial)
                    .chain()
                    .before(OriginRebaseRefreshAttachments),
                capture_rebased_positions
                    .after(OriginRebaseRefreshAttachments)
                    .before(WorldOriginRebaseSet),
            ),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            rebase_origin.in_set(WorldOriginRebaseSet),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            rebase_origin.in_set(WorldOriginRebaseSet),
        )?;
    Ok(())
}

type Anchors = QueryState<
    (
        Entity,
        &'static GlobalTransform,
        Option<&'static EntityIdentity>,
    ),
    With<FloatingOrigin3d>,
>;

fn rebase_origin(world: &mut World, anchors: &mut Anchors) {
    let settings = *world.resource::<FloatingOriginSettings3d>();
    if !settings.enabled
        || !settings.rebase_threshold.is_finite()
        || settings.rebase_threshold <= 0.0
    {
        return;
    }
    let Some((_, position)) = anchors
        .iter(world)
        .filter(|(entity, _, _)| {
            has_valid_spatial_ancestry(world, *entity) && !is_origin_exempt(world, *entity)
        })
        .map(|(entity, pose, identity)| (EntityOrderKey::new(entity, identity), pose.translation()))
        .filter(|(_, position)| position.is_finite())
        .min_by_key(|(key, _)| *key)
    else {
        return;
    };
    let masked = position.to_array();
    let masked = Vec3::from_array(std::array::from_fn(|i| {
        if settings.axis_mask[i] {
            masked[i]
        } else {
            0.0
        }
    }));
    if masked.as_dvec3().length() <= f64::from(settings.rebase_threshold) {
        return;
    }
    let snap = f64::from(settings.grid_snap);
    let delta = if snap.is_finite() && snap > 0.0 {
        Vec3::from_array(
            masked
                .to_array()
                .map(|axis| ((f64::from(axis) / snap).round_ties_even() * snap) as f32),
        )
    } else {
        masked
    };
    if delta == Vec3::ZERO || !delta.is_finite() {
        return;
    }
    // Validate before publishing any part of the transaction. A marked descendant would
    // otherwise still move through its ancestor, even when its own local is left untouched.
    let mut exemptions = query_including_disabled::<Entity, With<OriginExempt>>(world);
    let mut path = Vec::new();
    if exemptions
        .iter(world)
        .any(|marker| !valid_origin_domain(world, marker, &mut path))
    {
        return;
    }
    let mut offset = world.resource_mut::<WorldOriginOffset3d>();
    offset.accumulated_offset = offset.local_to_world_f64(delta);
    offset.generation = offset.generation.wrapping_add(1);
    offset.last_delta = delta;
    let event = WorldOriginRebaseEvent {
        delta,
        accumulated_offset: offset.accumulated_offset,
        generation: offset.generation,
    };
    world.insert_resource(event);
    run_schedule_respecting_disabled_policy(world, WorldOriginRebase);
    world.remove_resource::<WorldOriginRebaseEvent>();
    world.write_message(event);
}

type OriginNode = (Option<&'static ChildOf>, Has<Transform>, Has<OriginExempt>);

/// Resolves which local transforms carry the origin translation in the rebase schedule.
#[derive(SystemParam)]
pub struct SpatialRoots<'w, 's> {
    hierarchy: Query<'w, 's, OriginNode, Allow<Disabled>>,
    visited: Local<'s, EntityHashSet>,
}

impl SpatialRoots<'_, '_> {
    pub fn contains(&mut self, entity: Entity) -> bool {
        self.visited.clear();
        Self::is_root(entity, &mut self.visited, |node| {
            let (parent, transform, exempt) = self.hierarchy.get(node).ok()?;
            Some((parent.map(ChildOf::parent), transform, exempt))
        })
    }

    /// Checks the live hierarchy at an exclusive world boundary, including disabled relays.
    pub fn contains_in(world: &World, entity: Entity) -> bool {
        Self::is_root(entity, &mut EntityHashSet::default(), |node| {
            let node = world.get_entity(node).ok()?;
            Some((
                node.get::<ChildOf>().map(ChildOf::parent),
                node.contains::<Transform>(),
                node.contains::<OriginExempt>(),
            ))
        })
    }

    fn is_root(
        entity: Entity,
        visited: &mut EntityHashSet,
        lookup: impl Fn(Entity) -> Option<(Option<Entity>, bool, bool)>,
    ) -> bool {
        let mut cursor = Some(entity);
        while let Some(node) = cursor {
            let Some((parent, transform, exempt)) = lookup(node) else {
                return false;
            };
            if exempt || (transform != (node == entity)) || !visited.insert(node) {
                return false;
            }
            cursor = parent;
        }
        true
    }

    /// Resolves the inherited origin domain, rejecting cycles, missing ancestors and
    /// exempt markers underneath a movable root. Disabled relays still participate.
    pub fn checked_exemption(&mut self, entity: Entity) -> Option<bool> {
        self.visited.clear();
        let mut cursor = Some(entity);
        let (mut marked, mut fixed) = (false, false);
        while let Some(node) = cursor {
            if !self.visited.insert(node) {
                return None;
            }
            let (parent, transform, exempt) = self.hierarchy.get(node).ok()?;
            marked |= exempt;
            if transform || exempt {
                fixed = exempt;
            }
            cursor = parent.map(ChildOf::parent);
        }
        (!marked || fixed).then_some(fixed)
    }

    pub fn is_exempt(&mut self, entity: Entity) -> bool {
        self.visited.clear();
        let mut cursor = Some(entity);
        while let Some(node) = cursor {
            let Ok((parent, _, exempt)) = self.hierarchy.get(node) else {
                return false;
            };
            if exempt {
                return true;
            }
            if !self.visited.insert(node) {
                return false;
            }
            cursor = parent.map(ChildOf::parent);
        }
        false
    }
}

#[derive(SystemParam)]
struct ExemptSubtrees<'w, 's> {
    markers: Query<'w, 's, Entity, With<OriginExempt>>,
    children: Query<'w, 's, &'static Children>,
    pending: Local<'s, Vec<Entity>>,
}

fn shift_roots(
    event: Res<WorldOriginRebaseEvent>,
    mut poses: ResMut<WorldOriginRebasePoses3d>,
    globals: Query<(Entity, &GlobalTransform)>,
    mut transforms: Query<(Entity, &mut Transform, Option<&mut SpatialAffineOverride>)>,
    mut roots: SpatialRoots,
    mut exempt: ExemptSubtrees,
) {
    poses.translations.clear();
    poses.exempt.clear();
    exempt.pending.extend(exempt.markers.iter());
    while let Some(entity) = exempt.pending.pop() {
        if poses.exempt.insert(entity)
            && let Ok(children) = exempt.children.get(entity)
        {
            exempt.pending.extend(children.iter().copied());
        }
    }
    poses
        .translations
        .extend(globals.iter().map(|(entity, pose)| {
            let before = pose.translation();
            (entity, (before, before))
        }));
    for (entity, mut transform, exact) in &mut transforms {
        if roots.contains(entity) {
            transform.translation -= event.delta;
            if let Some(mut exact) = exact {
                exact.0.translation -= event.delta.as_dvec3();
            }
        }
    }
}

fn capture_rebased_positions(
    globals: Query<&GlobalTransform>,
    mut poses: ResMut<WorldOriginRebasePoses3d>,
) {
    poses.translations.retain(|&entity, (before, after)| {
        if let Ok(global) = globals.get(entity) {
            *after = global.translation();
        }
        before.is_finite() && after.is_finite()
    });
}
