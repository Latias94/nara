use nara_app::{App, CoreStage, PluginError, run_schedule_respecting_disabled_policy};
use nara_app::{
    FixedBytes, FixedCapturedResource, FixedCheckpointError, FixedResourceCheckpoint,
    FixedRestorePhase,
};
use nara_core::Vec3;
use nara_ecs::{
    Allow, Component, Disabled, Entity, Has, IntoScheduleConfigs, Local, Message, Query,
    QueryState, Res, ResMut, Resource, ScheduleLabel, SystemParam, SystemSet, With, World,
    bevy_ecs::entity::{EntityHashMap, EntityHashSet},
    query_including_disabled,
};
use std::sync::{Arc, Mutex, Weak};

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

impl WorldOriginRebaseEvent {
    /// Shift to subtract from a cached local translation, including roots below relays.
    pub fn local_delta(&self, world: &World, entity: Entity) -> Option<Vec3> {
        SpatialRoots::contains_in(world, entity).then_some(self.delta)
    }
}

// A checkpoint owns its step log. The world retains only weak subscriptions,
// so dropping a rollback window releases its history even without a restore.
type RebaseSteps = Mutex<Vec<Vec3>>;
#[derive(Resource, Default)]
struct RebaseHistory(Mutex<Vec<(u64, Weak<RebaseSteps>)>>);

impl RebaseHistory {
    fn subscribe(&self, generation: u64, steps: &Arc<RebaseSteps>) {
        let mut logs = self.0.lock().unwrap();
        logs.retain(|(_, log)| log.strong_count() > 0);
        logs.push((generation, Arc::downgrade(steps)));
    }

    fn advance(&mut self, generation: u64, delta: Vec3) {
        self.0.get_mut().unwrap().retain(|(start, weak)| {
            let Some(log) = weak.upgrade() else {
                return false;
            };
            let mut log = log.lock().unwrap();
            let index = generation.wrapping_sub(*start).wrapping_sub(1);
            if index <= log.len() as u64 {
                // A replay after rollback replaces the discarded future.
                log.truncate(index as usize);
                log.push(delta);
            }
            true
        });
    }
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
        if self.exempt.contains(&root) {
            Vec3::ZERO
        } else {
            self.translate_position(root, delta, -delta)
        }
    }
}

pub(super) fn install(app: &mut App) -> Result<(), PluginError> {
    app.include_disabled_entities_in_schedule(WorldOriginRebase)?
        .init_resource::<WorldOriginOffset3d>()?
        .init_resource::<RebaseHistory>()?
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
    world
        .resource_mut::<RebaseHistory>()
        .advance(event.generation, event.delta);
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
        Self::is_root(entity, |node| {
            let (parent, transform, exempt) = self.hierarchy.get(node).ok()?;
            Some((parent.map(ChildOf::parent), transform, exempt))
        })
    }

    /// Checks the live hierarchy at an exclusive world boundary, including disabled relays.
    pub fn contains_in(world: &World, entity: Entity) -> bool {
        Self::is_root(entity, |node| {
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
        lookup: impl Fn(Entity) -> Option<(Option<Entity>, bool, bool)>,
    ) -> bool {
        let Some((parent, transform, exempt)) = lookup(entity) else {
            return false;
        };
        if exempt || !transform {
            return false;
        }
        let Some(first_parent) = parent else {
            return true;
        };
        let parent_of = |node| lookup(node).and_then(|(parent, _, _)| parent);
        let mut cursor = Some(first_parent);
        let mut ahead = Some(first_parent);
        while let Some(node) = cursor {
            if node == entity {
                return false;
            }
            let Some((parent, transform, exempt)) = lookup(node) else {
                return false;
            };
            if exempt || transform {
                return false;
            }
            cursor = parent;
            if cursor.is_none() {
                return true;
            }
            ahead = ahead.and_then(parent_of).and_then(parent_of);
            if cursor == ahead {
                return false;
            }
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

impl FixedResourceCheckpoint for WorldOriginOffset3d {
    const KEY: &'static str = "nara.world-origin-3d.v1";
    fn optional() -> bool {
        true
    }
    fn capture(&self, world: &World) -> Result<FixedCapturedResource, FixedCheckpointError> {
        let saved = *self;
        let steps = Arc::new(RebaseSteps::default());
        if let Some(history) = world.get_resource::<RebaseHistory>() {
            history.subscribe(saved.generation, &steps);
        }
        // Subtracting a large delta is lossy. Keep both original translation representations.
        let mut roots = EntityHashMap::default();
        if let Some(mut query) = world.try_query_filtered::<(Entity, &Transform), Allow<Disabled>>()
        {
            for (entity, local) in query.iter(world) {
                if SpatialRoots::contains_in(world, entity) {
                    roots.insert(
                        entity,
                        (
                            local.translation,
                            world
                                .get::<SpatialAffineOverride>(entity)
                                .map(|a| a.0.translation),
                        ),
                    );
                }
            }
        }
        Ok(FixedCapturedResource {
            preflight: None,
            restore: Box::new(move |world, phase| {
                if phase == FixedRestorePhase::Write && world.get_resource::<Self>() != Some(&saved)
                {
                    let live = world.get_resource::<Self>().copied().unwrap_or_default();
                    let delta = glam::DVec3::from_array(live.accumulated_offset)
                        - glam::DVec3::from_array(saved.accumulated_offset);
                    let mut query = query_including_disabled::<Entity, With<Transform>>(world);
                    let current: Vec<_> = query
                        .iter(world)
                        .filter(|&id| SpatialRoots::contains_in(world, id))
                        .collect();
                    let log = steps.lock().unwrap();
                    let steps = usize::try_from(live.generation.wrapping_sub(saved.generation))
                        .ok()
                        .and_then(|count| log.get(..count));
                    for id in current {
                        let prior = roots.get(&id);
                        if let Some(mut local) = world.get_mut::<Transform>(id) {
                            local.translation = match prior {
                                Some(&(orig, _))
                                    if local.translation == orig
                                        || local.translation
                                            == steps.map_or_else(
                                                || (orig.as_dvec3() - delta).as_vec3(),
                                                |steps| steps.iter().fold(orig, |v, d| v - *d),
                                            ) =>
                                {
                                    orig
                                }
                                _ => (local.translation.as_dvec3() + delta).as_vec3(),
                            };
                        }
                        if let Some(mut exact) = world.get_mut::<SpatialAffineOverride>(id) {
                            exact.0.translation = match prior.and_then(|v| v.1) {
                                Some(orig)
                                    if exact.0.translation == orig
                                        || exact.0.translation
                                            == steps.map_or_else(
                                                || orig - delta,
                                                |steps| {
                                                    steps.iter().fold(orig, |v, d| v - d.as_dvec3())
                                                },
                                            ) =>
                                {
                                    orig
                                }
                                _ => exact.0.translation + delta,
                            };
                        }
                    }
                    world.insert_resource(saved);
                }
                if phase == FixedRestorePhase::Finalize {
                    world.insert_resource(WorldOriginRebasePoses3d::default());
                    super::propagation::restore_spatial(world).map_err(|_| {
                        FixedCheckpointError::ResourceRestoreMismatch {
                            resource: Self::KEY,
                            reason: "spatial propagation failed",
                        }
                    })?;
                }
                Ok(())
            }),
        })
    }
    fn encode(&self, _: &World, out: &mut FixedBytes<'_>) {
        for v in self.accumulated_offset {
            out.f64(v);
        }
        out.u64(self.generation);
        out.floats(self.last_delta.to_array());
    }
}

#[test]
fn rollback_across_rebase_restores_both_translation_representations() {
    use crate::spatial::{EnvironmentHistory3d, SpatialPlugin, WindPhase3d, WorldWind3d};
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    app.register_resource_checkpoint::<WorldOriginOffset3d>()
        .unwrap();
    let world = app.world_mut().unwrap();
    let local = Transform::from_xyz(16_777_216., 1.25, 0.);
    let exact = SpatialAffineOverride(glam::DAffine3::from_translation(glam::DVec3::new(
        16_777_216.25,
        1.25,
        0.,
    )));
    let root = world.spawn((FloatingOrigin3d, local, exact)).id();
    let exempt = world.spawn((Transform::default(), OriginExempt)).id();
    let wind = WindPhase3d::at_time(&WorldWind3d::default(), 1.);
    world.insert_resource(wind);
    world.insert_resource(EnvironmentHistory3d::default());
    world.run_system_cached(propagate_spatial).unwrap();
    let before = *world.get::<GlobalTransform>(root).unwrap();
    let offset = *world.resource::<WorldOriginOffset3d>();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let shifted = *world.resource::<WorldOriginOffset3d>();
    assert_eq!(shifted.generation, 1);
    assert_eq!(
        world
            .resource::<WorldOriginRebasePoses3d>()
            .root_translation_rounding(exempt, shifted.last_delta),
        Vec3::ZERO
    );
    world
        .resource_mut::<WindPhase3d>()
        .advance(&WorldWind3d::default(), 2.);
    world.resource_mut::<EnvironmentHistory3d>().advance(2.);
    app.restore_fixed_timeline(&checkpoint).unwrap();
    let world = app.world();
    assert_eq!(*world.resource::<WindPhase3d>(), wind);
    assert_eq!(
        *world.resource::<EnvironmentHistory3d>(),
        EnvironmentHistory3d::default()
    );
    let restored = *world.resource::<WorldOriginOffset3d>();
    assert_eq!(restored, offset);
    assert_eq!(world.get::<Transform>(root), Some(&local));
    assert_eq!(world.get::<SpatialAffineOverride>(root), Some(&exact));
    assert_eq!(world.get::<GlobalTransform>(root), Some(&before));
    assert_eq!(
        restored.local_to_world_f64(world.get::<GlobalTransform>(root).unwrap().translation()),
        offset.local_to_world_f64(before.translation())
    );
}

#[test]
fn rollback_replays_rounding_and_respects_already_restored_roots() {
    use crate::spatial::SpatialPlugin;
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    app.register_resource_checkpoint::<WorldOriginOffset3d>()
        .unwrap();
    let world = app.world_mut().unwrap();
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_xyz(16_777_216., 0., 0.)))
        .id();
    let original = Transform::from_xyz(0.125, 0., 0.);
    let exact = SpatialAffineOverride(crate::spatial::double_trs(original));
    let roots = [(); 2].map(|_| world.spawn((original, exact)).id());
    let checkpoint = app.capture_fixed_timeline().unwrap();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(anchor)
        .unwrap()
        .translation
        .x = -16_773_120.;
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(world.resource::<WorldOriginOffset3d>().generation, 2);
    assert_eq!(
        world.get::<Transform>(roots[0]).unwrap().translation.x,
        -4096.
    );
    world.entity_mut(roots[1]).insert((original, exact));
    app.restore_fixed_timeline(&checkpoint).unwrap();
    for root in roots {
        assert_eq!(app.world().get::<Transform>(root), Some(&original));
        assert_eq!(app.world().get::<SpatialAffineOverride>(root), Some(&exact));
    }
}

#[test]
fn spatial_roots_contains_in_handles_relays_exemptions_cycles_and_dangling_parents() {
    use nara_ecs::bevy_ecs::{relationship::RelationshipHookMode, system::SystemState};

    let mut world = World::new();

    // Plain roots with and without Transform.
    let root = world.spawn(Transform::IDENTITY).id();
    let transformless_root = world.spawn_empty().id();

    // Nested child under a Transform parent.
    let nested_child = world.spawn((ChildOf(root), Transform::IDENTITY)).id();
    let relay_below_root = world.spawn(ChildOf(root)).id();
    let nested_under_relay = world
        .spawn((ChildOf(relay_below_root), Transform::IDENTITY))
        .id();

    // Transform below one or more transformless relays (including a disabled relay).
    let relay_top = world.spawn_empty().id();
    let relay_mid = world.spawn((ChildOf(relay_top), Disabled)).id();
    let root_under_relays = world.spawn((ChildOf(relay_mid), Transform::IDENTITY)).id();

    // OriginExempt on entity itself and on an ancestor relay.
    let exempt_root = world.spawn((Transform::IDENTITY, OriginExempt)).id();
    let exempt_relay = world.spawn(OriginExempt).id();
    let under_exempt_relay = world
        .spawn((ChildOf(exempt_relay), Transform::IDENTITY))
        .id();

    // Self-cycle on entity and lasso onto a relay self-cycle.
    let self_cycle = world.spawn(Transform::IDENTITY).id();
    world
        .entity_mut(self_cycle)
        .insert_with_relationship_hook_mode(ChildOf(self_cycle), RelationshipHookMode::Skip);
    assert_eq!(
        world.get::<ChildOf>(self_cycle).map(ChildOf::parent),
        Some(self_cycle)
    );
    let relay_self_cycle = world.spawn_empty().id();
    world
        .entity_mut(relay_self_cycle)
        .insert_with_relationship_hook_mode(ChildOf(relay_self_cycle), RelationshipHookMode::Skip);
    assert_eq!(
        world.get::<ChildOf>(relay_self_cycle).map(ChildOf::parent),
        Some(relay_self_cycle)
    );
    let under_relay_self_cycle = world
        .spawn((ChildOf(relay_self_cycle), Transform::IDENTITY))
        .id();

    // 2-cycle containing entity and lasso onto a 2-cycle of relays.
    let two_a = world.spawn(Transform::IDENTITY).id();
    let two_b = world.spawn(ChildOf(two_a)).id();
    world.entity_mut(two_a).insert(ChildOf(two_b));
    let relay_two_a = world.spawn_empty().id();
    let relay_two_b = world.spawn(ChildOf(relay_two_a)).id();
    world.entity_mut(relay_two_a).insert(ChildOf(relay_two_b));
    let under_relay_two_cycle = world
        .spawn((ChildOf(relay_two_a), Transform::IDENTITY))
        .id();

    // 3-cycle containing entity and lasso onto a 3-cycle of relays.
    let three_a = world.spawn(Transform::IDENTITY).id();
    let three_b = world.spawn(ChildOf(three_a)).id();
    let three_c = world.spawn(ChildOf(three_b)).id();
    world.entity_mut(three_a).insert(ChildOf(three_c));
    let relay_three_a = world.spawn_empty().id();
    let relay_three_b = world.spawn(ChildOf(relay_three_a)).id();
    let relay_three_c = world.spawn(ChildOf(relay_three_b)).id();
    world
        .entity_mut(relay_three_a)
        .insert(ChildOf(relay_three_c));
    let under_relay_three_cycle = world
        .spawn((ChildOf(relay_three_a), Transform::IDENTITY))
        .id();

    // Dangling ChildOf directly and through a relay.
    let dead_parent = world.spawn_empty().id();
    world.despawn(dead_parent);
    let dangling_direct = world.spawn(Transform::IDENTITY).id();
    world
        .entity_mut(dangling_direct)
        .insert_with_relationship_hook_mode(ChildOf(dead_parent), RelationshipHookMode::Skip);
    assert_eq!(
        world.get::<ChildOf>(dangling_direct).map(ChildOf::parent),
        Some(dead_parent)
    );
    let dangling_relay = world.spawn_empty().id();
    world
        .entity_mut(dangling_relay)
        .insert_with_relationship_hook_mode(ChildOf(dead_parent), RelationshipHookMode::Skip);
    assert_eq!(
        world.get::<ChildOf>(dangling_relay).map(ChildOf::parent),
        Some(dead_parent)
    );
    let dangling_via_relay = world
        .spawn((ChildOf(dangling_relay), Transform::IDENTITY))
        .id();

    let cases = [
        ("root", root, true),
        ("transformless_root", transformless_root, false),
        ("nested_child", nested_child, false),
        ("nested_under_relay", nested_under_relay, false),
        ("relay_top", relay_top, false),
        ("relay_mid", relay_mid, false),
        ("root_under_relays", root_under_relays, true),
        ("exempt_root", exempt_root, false),
        ("under_exempt_relay", under_exempt_relay, false),
        ("self_cycle", self_cycle, false),
        ("under_relay_self_cycle", under_relay_self_cycle, false),
        ("two_cycle", two_a, false),
        ("under_relay_two_cycle", under_relay_two_cycle, false),
        ("three_cycle", three_a, false),
        ("under_relay_three_cycle", under_relay_three_cycle, false),
        ("dead_parent", dead_parent, false),
        ("dangling_direct", dangling_direct, false),
        ("dangling_via_relay", dangling_via_relay, false),
    ];

    let mut state: SystemState<SpatialRoots> = SystemState::new(&mut world);
    for (label, entity, expected) in cases {
        assert_eq!(
            SpatialRoots::contains_in(&world, entity),
            expected,
            "contains_in mismatch for {label}"
        );
        let mut roots = state.get_mut(&mut world).unwrap();
        assert_eq!(
            roots.contains(entity),
            expected,
            "contains mismatch for {label}"
        );
    }
}

#[test]
fn spatial_roots_is_root_skips_extra_lookup_when_cursor_reaches_none() {
    let mut world = World::new();
    let relay_top = world.spawn_empty().id();
    let child_root = world.spawn((ChildOf(relay_top), Transform::IDENTITY)).id();

    let lookups = std::cell::Cell::new(0usize);
    let is_root = SpatialRoots::is_root(child_root, |node| {
        lookups.set(lookups.get() + 1);
        let entity = world.get_entity(node).ok()?;
        Some((
            entity.get::<ChildOf>().map(ChildOf::parent),
            entity.contains::<Transform>(),
            entity.contains::<OriginExempt>(),
        ))
    });
    assert!(is_root);
    // One lookup for `child_root` and one for `relay_top`; no redundant `ahead` probe after
    // `cursor` becomes `None`.
    assert_eq!(lookups.get(), 2);
}
