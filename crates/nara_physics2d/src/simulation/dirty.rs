use super::*;
use crate::{
    Damping2d, Dominance2d, ExternalForce2d, ExternalForceAtPoint2d, ExternalImpulse2d,
    ExternalImpulseAtPoint2d, GravityScale2d, LockedAxes2d, PhysicsDisablePolicy2d, Velocity2d,
};
use bevy_ecs::{
    change_detection::{ContiguousRef, DetectChanges, Ref, Tick},
    entity_disabling::DefaultQueryFilters,
    lifecycle::{AddEvent, RemoveEvent},
    observer::{Observer, On},
    prelude::{Component, FromWorld, RemovedComponents, World},
    query::ArchetypeFilter,
    system::{SystemChangeTick, SystemParam},
};
use nara_ecs::Disabled;

type Edits<'w, 's, T> = FilteredEdits<'w, 's, T, BodyFilter>;

#[derive(SystemParam)]
struct FilteredEdits<'w, 's, T: Component, F: ArchetypeFilter + 'static> {
    changed: Query<'w, 's, (Entity, Ref<'static, T>), F>,
    removed: RemovedComponents<'w, 's, T>,
}

impl<T: Component, F: ArchetypeFilter + 'static> FilteredEdits<'_, '_, T, F> {
    fn collect(&mut self, dirty: &mut EntityHashSet, ticks: &SystemChangeTick) -> bool {
        self.collect_matching(dirty, ticks, |_, _, _| true)
    }

    fn collect_matching(
        &mut self,
        dirty: &mut EntityHashSet,
        ticks: &SystemChangeTick,
        mut relevant: impl FnMut(Entity, &T, Tick) -> bool,
    ) -> bool {
        if let Ok(tables) = self.changed.contiguous_iter() {
            for (entities, values) in tables {
                let (values, changes) = ContiguousRef::split(values);
                if changes.summary_tick_is_changed() == Some(false) {
                    continue;
                }
                dirty.extend(
                    entities
                        .iter()
                        .zip(values)
                        .zip(changes.changed())
                        .filter_map(|((&entity, value), &changed)| {
                            (changed.is_newer_than(ticks.last_run(), ticks.this_run())
                                && relevant(entity, value, changed))
                            .then_some(entity)
                        }),
                );
            }
        } else {
            dirty.extend(self.changed.iter().filter_map(|(entity, value)| {
                (value.is_changed() && relevant(entity, &value, value.last_changed()))
                    .then_some(entity)
            }));
        }
        let missed = self
            .removed
            .messages()
            .is_some_and(|messages| self.removed.reader().missed_messages(messages) != 0);
        dirty.extend(self.removed.read());
        missed
    }
}

#[derive(Resource, Default)]
pub(crate) struct Membership(EntityHashSet);

struct Work {
    dirty: EntityHashSet,
    ordered: Vec<(bool, (Option<u32>, BodyOrder), Entity)>,
}

// Observe the same disabling components that the body query captures at initialization.
impl FromWorld for Work {
    fn from_world(world: &mut World) -> Self {
        let filters: Vec<_> = world
            .get_resource::<DefaultQueryFilters>()
            .into_iter()
            .flat_map(DefaultQueryFilters::disabling_ids)
            .collect();
        if !filters.is_empty() {
            world.spawn(
                Observer::new(|event: On<AddEvent>, mut edits: ResMut<Membership>| {
                    edits.0.insert(event.entity);
                })
                .with_components(filters.iter().copied()),
            );
            world.spawn(
                Observer::new(|event: On<RemoveEvent>, mut edits: ResMut<Membership>| {
                    edits.0.insert(event.entity);
                })
                .with_components(filters),
            );
        }
        Self {
            dirty: EntityHashSet::default(),
            ordered: Vec::new(),
        }
    }
}

#[derive(SystemParam)]
pub(crate) struct BodyEdits<'w, 's> {
    work: Local<'s, Work>,
    membership: ResMut<'w, Membership>,
    policy: FilteredEdits<'w, 's, PhysicsDisablePolicy2d, With<Disabled>>,
    ticks: SystemChangeTick,
    point_forces: Query<'w, 's, Entity, (BodyFilter, With<ExternalForceAtPoint2d>)>,
    rigid_body: Edits<'w, 's, RigidBody2d>,
    body_3d: Edits<'w, 's, RigidBody3d>,
    motor: Edits<'w, 's, CharacterMotor2d>,
    entity_identity: Edits<'w, 's, EntityIdentity>,
    tilemap_collider_order: Edits<'w, 's, crate::tilemap::TilemapColliderOrder>,
    collider: Edits<'w, 's, Collider2d>,
    compound_collider: Edits<'w, 's, CompoundCollider2d>,
    collision_groups: Edits<'w, 's, CollisionGroups2d>,
    physics_material: Edits<'w, 's, PhysicsMaterial>,
    one_way_collider: Edits<'w, 's, OneWayCollider2d>,
    mass_properties: Edits<'w, 's, MassProperties2d>,
    physics_interpolation: Edits<'w, 's, PhysicsInterpolation>,
    ccd: Edits<'w, 's, Ccd2d>,
    child_of: Edits<'w, 's, ChildOf>,
    sensor: Edits<'w, 's, Sensor2d>,
    teleport: Edits<'w, 's, Teleport2d>,
    transform: Edits<'w, 's, Transform>,
    // The propagated global covers edits on ancestors, including transformless relays.
    global_transform: FilteredEdits<'w, 's, GlobalTransform, (BodyFilter, With<ChildOf>)>,
    velocity: Edits<'w, 's, Velocity2d>,
    external_force: Edits<'w, 's, ExternalForce2d>,
    external_impulse: Edits<'w, 's, ExternalImpulse2d>,
    external_force_at_point: Edits<'w, 's, ExternalForceAtPoint2d>,
    external_impulse_at_point: Edits<'w, 's, ExternalImpulseAtPoint2d>,
    dominance: Edits<'w, 's, Dominance2d>,
    damping: Edits<'w, 's, Damping2d>,
    gravity_scale: Edits<'w, 's, GravityScale2d>,
    locked_axes: Edits<'w, 's, LockedAxes2d>,
}

impl BodyEdits<'_, '_> {
    pub(super) fn collect(
        &mut self,
        physics: &PhysicsWorld2d,
        bodies: &Query<BodyInput, BodyFilter>,
        full: bool,
    ) -> impl Iterator<Item = (bool, Entity)> + '_ {
        let Work { dirty, ordered } = &mut *self.work;
        let missed = [
            self.policy.collect(dirty, &self.ticks),
            self.rigid_body.collect(dirty, &self.ticks),
            self.body_3d.collect(dirty, &self.ticks),
            self.motor.collect(dirty, &self.ticks),
            self.entity_identity.collect(dirty, &self.ticks),
            self.tilemap_collider_order.collect(dirty, &self.ticks),
            self.collider.collect(dirty, &self.ticks),
            self.compound_collider.collect(dirty, &self.ticks),
            self.collision_groups.collect(dirty, &self.ticks),
            self.physics_material.collect(dirty, &self.ticks),
            self.one_way_collider.collect(dirty, &self.ticks),
            self.mass_properties.collect(dirty, &self.ticks),
            self.physics_interpolation.collect(dirty, &self.ticks),
            self.ccd.collect(dirty, &self.ticks),
            self.child_of.collect(dirty, &self.ticks),
            self.sensor.collect(dirty, &self.ticks),
            self.teleport.collect(dirty, &self.ticks),
            self.transform
                .collect_matching(dirty, &self.ticks, |entity, local, tick| {
                    physics.body_transform_changed(entity, local, tick)
                }),
            self.global_transform.collect(dirty, &self.ticks),
            self.velocity.collect(dirty, &self.ticks),
            self.external_force.collect(dirty, &self.ticks),
            self.external_impulse.collect(dirty, &self.ticks),
            self.external_force_at_point.collect(dirty, &self.ticks),
            self.external_impulse_at_point.collect(dirty, &self.ticks),
            self.dominance.collect(dirty, &self.ticks),
            self.damping.collect(dirty, &self.ticks),
            self.gravity_scale.collect(dirty, &self.ticks),
            self.locked_axes.collect(dirty, &self.ticks),
        ]
        .into_iter()
        .any(|missed| missed);
        dirty.extend(self.membership.0.drain());
        if full || missed || !physics.is_synchronized() {
            dirty.extend(bodies.iter().map(|input| input.entity));
            dirty.extend(physics.body_entities());
        }
        dirty.extend(physics.error_entities());
        // Torque depends on the current center of mass even for a constant world-space force.
        dirty.extend(&self.point_forces);
        for entity in dirty.drain() {
            if let Ok(input) = bodies.get(entity) {
                ordered.push((true, registration_order(input.order_key()), entity));
            } else if physics.contains_body(entity) {
                ordered.push((
                    false,
                    registration_order(physics.body_order_key(entity)),
                    entity,
                ));
            }
        }
        // Retire in the prior order before registering in the new order.
        #[cfg(feature = "reelback")]
        if physics.is_networked_baryx() {
            ordered.sort_unstable_by_key(|&(present, _, e)| {
                (present, physics.networked_entity_key(e), e)
            });
        } else {
            ordered.sort_unstable();
        }
        #[cfg(not(feature = "reelback"))]
        ordered.sort_unstable();
        ordered
            .drain(..)
            .map(|(present, _, entity)| (present, entity))
    }
}

#[cfg(test)]
#[test]
fn static_bodies_sync_only_on_edits_and_reconcile_after_restore() {
    for &backend in crate::simulation::TEST_BACKENDS {
        use std::time::Duration;
        let mut app = nara_app::App::new();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
        let world = app.world_mut().unwrap();
        let parent = world.spawn(Transform::default()).id();
        let child = world.spawn((Collider2d::circle(1.0), ChildOf(parent))).id();
        for _ in 0..128 {
            world.spawn(Collider2d::circle(1.0));
        }
        let step = |app: &mut nara_app::App| {
            app.step_fixed(Duration::from_millis(16)).unwrap();
            app.world().resource::<PhysicsWorld2d>().test_counts().0
        };
        assert_eq!(step(&mut app), 129);
        assert_eq!(step(&mut app), 0);
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(parent)
            .unwrap()
            .set_xy(Vec2::X);
        assert_eq!(step(&mut app), 1);
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert_eq!(physics.body_pose(child).unwrap().translation, Vec2::X);
        let checkpoint = physics.capture_checkpoint();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .restore_checkpoint(&checkpoint);
        assert_eq!(step(&mut app), 129);
        app.world_mut()
            .unwrap()
            .entity_mut(child)
            .insert(nara_ecs::Disabled);
        assert_eq!(step(&mut app), 0);
        assert!(
            app.world()
                .resource::<PhysicsWorld2d>()
                .body_pose(child)
                .is_none()
        );
        app.world_mut()
            .unwrap()
            .entity_mut(child)
            .remove::<nara_ecs::Disabled>();
        assert_eq!(step(&mut app), 1);
    }
}

#[cfg(test)]
#[test]
fn custom_disabling_component_removes_sleep_policy_body_from_queries() {
    #[derive(nara_ecs::Component)]
    struct Suspended;
    for &backend in TEST_BACKENDS {
        let mut app = nara_app::App::new();
        app.world_mut()
            .unwrap()
            .register_disabling_component::<Suspended>();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
        let e = app
            .world_mut()
            .unwrap()
            .spawn((Collider2d::circle(1.), PhysicsDisablePolicy2d::Sleep))
            .id();
        for disabled in [false, true, false] {
            if disabled {
                app.world_mut().unwrap().entity_mut(e).insert(Suspended);
            } else {
                app.world_mut().unwrap().entity_mut(e).remove::<Suspended>();
            }
            app.step_fixed(nara_app::FixedTime::DEFAULT_TIMESTEP)
                .unwrap();
            let p = app.world().resource::<PhysicsWorld2d>();
            assert_eq!(p.contains_body(e), !disabled);
            assert_eq!(
                p.colliders_at_point(Vec2::ZERO, Default::default())
                    .unwrap()
                    .contains(&e),
                !disabled
            );
        }
    }
}
