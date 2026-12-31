use nara_ecs::{
    Component, DetectChanges, Entity, EntityHashSet, Local, Mut, On, Or, Query, Ref,
    RemovedComponents, Res, ResMut, Resource, SystemParam, With, World,
    bevy_ecs::{
        change_detection::{ContiguousRef, Tick},
        entity_disabling::DefaultQueryFilters,
        lifecycle::{AddEvent, Insert, Remove, RemoveEvent},
        observer::Observer,
        query::ArchetypeFilter,
        system::{SystemChangeTick, SystemState},
    },
};
use nara_scene::{
    EntityIdentity, EntityOrderKey,
    components::MeshCollider3d,
    spatial::{ChildOf, Children, GlobalTransform, Transform},
};

use crate::{
    Ccd3d, Collider3d, ColliderOffset3d, CollisionGroups3d, CompoundCollider3d, Damping3d,
    Dominance3d, ExternalForce3d, ExternalForceAtPoint3d, ExternalImpulse3d,
    ExternalImpulseAtPoint3d, GravityScale3d, LockedAxes3d, MassProperties3d, PhysicsMaterial,
    RigidBody3d, Sensor3d, Sleeping3d, StepForce3d, Teleport3d, Velocity3d,
};

use super::{PhysicsWorld3d, bodies::BodyFilter, registration_order};

#[derive(Default, Resource)]
pub(super) struct StructuralEdits {
    membership: EntityHashSet,
    hierarchy: EntityHashSet,
}

pub(crate) fn register_structural_edits(world: &mut World) {
    world.init_resource::<StructuralEdits>();
    world.init_resource::<DirtyBodies>();
    world.add_observer(
        |event: On<Insert<ChildOf>>, mut edits: ResMut<StructuralEdits>| {
            edits.hierarchy.insert(event.entity);
        },
    );
    world.add_observer(
        |event: On<Remove<ChildOf>>, mut edits: ResMut<StructuralEdits>| {
            edits.hierarchy.insert(event.entity);
        },
    );
}

fn observe_body_membership(
    world: &mut World,
    known: &mut Vec<nara_ecs::bevy_ecs::component::ComponentId>,
) {
    let filters: Vec<_> = world
        .get_resource::<DefaultQueryFilters>()
        .into_iter()
        .flat_map(DefaultQueryFilters::disabling_ids)
        .filter(|id| !known.contains(id))
        .collect();
    if !filters.is_empty() {
        known.extend_from_slice(&filters);
        // Components may already be present when registered as disabling.
        let mut all = nara_ecs::query_including_disabled::<Entity, BodyFilter>(world);
        world.resource_scope(|world, mut edits: Mut<StructuralEdits>| {
            edits.membership.extend(
                all.iter(world)
                    .filter(|&e| filters.iter().any(|&id| world.entity(e).contains_id(id))),
            );
        });
        world.spawn(
            Observer::new(|event: On<AddEvent>, mut edits: ResMut<StructuralEdits>| {
                edits.membership.insert(event.entity);
            })
            .with_components(filters.iter().copied()),
        );
        world.spawn(
            Observer::new(
                |event: On<RemoveEvent>, mut edits: ResMut<StructuralEdits>| {
                    edits.membership.insert(event.entity);
                },
            )
            .with_components(filters),
        );
    }
}

#[derive(Default)]
struct RowScans {
    #[cfg(test)]
    rows: usize,
}

impl RowScans {
    fn visit(&mut self, _count: usize) {
        #[cfg(test)]
        {
            self.rows += _count;
        }
    }
}

#[derive(SystemParam)]
struct Edits<'w, 's, T: Component, Filter: ArchetypeFilter + 'static = BodyFilter> {
    input: Query<'w, 's, (Entity, Ref<'static, T>), Filter>,
    removed: RemovedComponents<'w, 's, T>,
}

impl<T: Component, Filter: ArchetypeFilter + 'static> Edits<'_, '_, T, Filter> {
    fn changed(
        &self,
        ticks: &SystemChangeTick,
        scans: &mut RowScans,
        mut record: impl FnMut(Entity, Tick),
    ) {
        if let Ok(tables) = self.input.contiguous_iter() {
            for (entities, values) in tables {
                let (_, changes) = ContiguousRef::split(values);
                if changes.summary_tick_is_changed() == Some(false) {
                    continue;
                }
                scans.visit(entities.len());
                for (&entity, &tick) in entities.iter().zip(changes.changed()) {
                    if tick.is_newer_than(ticks.last_run(), ticks.this_run()) {
                        record(entity, tick);
                    }
                }
            }
        } else {
            for (entity, value) in &self.input {
                scans.visit(1);
                if value.is_changed() {
                    record(entity, value.last_changed());
                }
            }
        }
    }

    fn removed(&mut self, mut record: impl FnMut(Entity)) -> bool {
        let missed = self
            .removed
            .messages()
            .is_some_and(|messages| self.removed.reader().missed_messages(messages) != 0);
        for entity in self.removed.read() {
            record(entity);
        }
        missed
    }

    fn collect(
        &mut self,
        ticks: &SystemChangeTick,
        scans: &mut RowScans,
        dirty: &mut EntityHashSet,
    ) -> bool {
        self.changed(ticks, scans, |entity, _| {
            dirty.insert(entity);
        });
        self.removed(|entity| {
            dirty.insert(entity);
        })
    }
}

type TransformFilter = Or<(
    With<RigidBody3d>,
    With<Collider3d>,
    With<CompoundCollider3d>,
    With<MeshCollider3d>,
    With<Children>,
)>;

#[derive(SystemParam)]
pub(crate) struct BodyEdits<'w, 's> {
    rigid_body: Edits<'w, 's, RigidBody3d>,
    identity: Edits<'w, 's, EntityIdentity>,
    collider: Edits<'w, 's, Collider3d>,
    compound: Edits<'w, 's, CompoundCollider3d>,
    offset: Edits<'w, 's, ColliderOffset3d>,
    mesh_collider: Edits<'w, 's, MeshCollider3d>,
    transform: Edits<'w, 's, Transform, TransformFilter>,
    global: Edits<'w, 's, GlobalTransform>,
    velocity: Edits<'w, 's, Velocity3d>,
    sleeping: Edits<'w, 's, Sleeping3d>,
    mass: Edits<'w, 's, MassProperties3d>,
    dominance: Edits<'w, 's, Dominance3d>,
    force: Edits<'w, 's, ExternalForce3d>,
    step_force: Edits<'w, 's, StepForce3d>,
    force_at_point: Query<'w, 's, (Entity, &'static ExternalForceAtPoint3d), BodyFilter>,
    removed_force_at_point: RemovedComponents<'w, 's, ExternalForceAtPoint3d>,
    impulse: Edits<'w, 's, ExternalImpulse3d>,
    impulse_at_point: Edits<'w, 's, ExternalImpulseAtPoint3d>,
    teleport: Edits<'w, 's, Teleport3d>,
    material: Edits<'w, 's, PhysicsMaterial>,
    groups: Edits<'w, 's, CollisionGroups3d>,
    sensor: Edits<'w, 's, Sensor3d>,
    ccd: Edits<'w, 's, Ccd3d>,
    damping: Edits<'w, 's, Damping3d>,
    gravity: Edits<'w, 's, GravityScale3d>,
    locked_axes: Edits<'w, 's, LockedAxes3d>,
    structural: ResMut<'w, StructuralEdits>,
    identities: Query<'w, 's, &'static EntityIdentity>,
    children: Query<'w, 's, &'static Children>,
    bodies: Query<'w, 's, Entity, BodyFilter>,
    ticks: SystemChangeTick,
}

#[derive(Default, Resource)]
pub(crate) struct DirtyBodies {
    dirty: EntityHashSet,
    pub(crate) disabled: EntityHashSet,
    pending_branches: Vec<Entity>,
    visited: EntityHashSet,
    pub(crate) ordered: Vec<Entity>,
    #[cfg(test)]
    pub(crate) scanned_rows: usize,
}

type UnfilteredEdits = SystemState<(BodyEdits<'static, 'static>, Res<'static, PhysicsWorld3d>)>;

pub(crate) fn collect_body_edits(
    world: &mut World,
    mut state: Local<Option<UnfilteredEdits>>,
    mut known: Local<Vec<nara_ecs::bevy_ecs::component::ComponentId>>,
) {
    if world
        .get_resource::<DefaultQueryFilters>()
        .is_some_and(|f| f.disabling_ids().count() != known.len())
    {
        observe_body_membership(world, &mut known);
    }
    let state = state.get_or_insert_with(|| {
        world
            .try_resource_scope(|world, _: Mut<DefaultQueryFilters>| SystemState::new(world))
            .unwrap_or_else(|| SystemState::new(world))
    });
    world.resource_scope(|world, mut work: Mut<DirtyBodies>| {
        match state.get_mut(world) {
            Ok((mut edits, physics)) => edits.collect(&physics, &mut work),
            Err(_) => work.ordered.clear(),
        }
        let work = &mut *work;
        work.disabled.clear();
        work.disabled
            .extend(work.ordered.iter().copied().filter(|&e| {
                world
                    .get_entity(e)
                    .is_ok_and(|actor| known.iter().any(|&id| actor.contains_id(id)))
            }));
    });
}

impl BodyEdits<'_, '_> {
    fn collect(&mut self, physics: &PhysicsWorld3d, work: &mut DirtyBodies) {
        let dirty = &mut work.dirty;
        let branches = &mut work.pending_branches;
        let ticks = &self.ticks;
        let bodies = &self.bodies;
        let mut scans = RowScans::default();
        dirty.extend(self.structural.membership.drain());
        for entity in self.structural.hierarchy.drain() {
            dirty.insert(entity);
            branches.push(entity);
        }
        let mut missed = [
            self.rigid_body.collect(ticks, &mut scans, dirty),
            self.identity.collect(ticks, &mut scans, dirty),
            self.collider.collect(ticks, &mut scans, dirty),
            self.compound.collect(ticks, &mut scans, dirty),
            self.offset.collect(ticks, &mut scans, dirty),
            self.mesh_collider.collect(ticks, &mut scans, dirty),
            self.mass.collect(ticks, &mut scans, dirty),
            self.dominance.collect(ticks, &mut scans, dirty),
            self.force.collect(ticks, &mut scans, dirty),
            self.step_force.collect(ticks, &mut scans, dirty),
            self.impulse.collect(ticks, &mut scans, dirty),
            self.impulse_at_point.collect(ticks, &mut scans, dirty),
            self.teleport.collect(ticks, &mut scans, dirty),
            self.material.collect(ticks, &mut scans, dirty),
            self.groups.collect(ticks, &mut scans, dirty),
            self.sensor.collect(ticks, &mut scans, dirty),
            self.ccd.collect(ticks, &mut scans, dirty),
            self.damping.collect(ticks, &mut scans, dirty),
            self.gravity.collect(ticks, &mut scans, dirty),
            self.locked_axes.collect(ticks, &mut scans, dirty),
        ]
        .into_iter()
        .any(|missed| missed);
        // The center of mass can move relative to a persistent world-space force point.
        dirty.extend(self.force_at_point.iter().map(|(entity, _)| entity));
        missed |= self
            .removed_force_at_point
            .messages()
            .is_some_and(|messages| {
                self.removed_force_at_point
                    .reader()
                    .missed_messages(messages)
                    != 0
            });
        dirty.extend(self.removed_force_at_point.read());

        self.transform.changed(ticks, &mut scans, |entity, tick| {
            if physics
                .body_transform_written(entity)
                .map_or_else(|| bodies.contains(entity), |written| written != Some(tick))
            {
                dirty.insert(entity);
            }
            if self.children.contains(entity) {
                branches.push(entity);
            }
        });
        self.velocity.changed(ticks, &mut scans, |entity, tick| {
            if physics
                .body_velocity_written(entity)
                .map_or_else(|| bodies.contains(entity), |written| written != Some(tick))
            {
                dirty.insert(entity);
            }
        });
        self.sleeping.changed(ticks, &mut scans, |entity, tick| {
            if physics
                .body_sleeping_written(entity)
                .map_or_else(|| bodies.contains(entity), |written| written != Some(tick))
            {
                dirty.insert(entity);
            }
        });
        self.global.changed(ticks, &mut scans, |entity, _| {
            if physics
                .body_is_dynamic(entity)
                .map_or_else(|| bodies.contains(entity), |is_dyn| !is_dyn)
            {
                dirty.insert(entity);
            }
        });
        missed |= self.transform.removed(|entity| {
            dirty.insert(entity);
            branches.push(entity);
        });
        missed |= self.global.removed(|entity| {
            dirty.insert(entity);
        });
        missed |= self.velocity.removed(|entity| {
            dirty.insert(entity);
        });
        missed |= self.sleeping.removed(|entity| {
            dirty.insert(entity);
        });

        while let Some(entity) = branches.pop() {
            if !work.visited.insert(entity) {
                continue;
            }
            if let Ok(children) = self.children.get(entity) {
                for child in children.iter().copied() {
                    if bodies.contains(child) {
                        dirty.insert(child);
                    }
                    branches.push(child);
                }
            }
        }
        work.visited.clear();

        if !physics.is_initialized() || physics.needs_reconcile_ecs() || missed {
            dirty.extend(bodies.iter());
            physics.extend_registered_entities(dirty);
        }
        // A rejected native transaction leaves unchanged ECS inputs pending for retry.
        #[cfg(feature = "baryx")]
        match &physics.inner {
            crate::backend::WorldInner3d::Baryx(world) => dirty.extend(world.retry_entities()),
            #[cfg(feature = "rapier")]
            crate::backend::WorldInner3d::Rapier(_) => {}
        }
        work.ordered.clear();
        work.ordered.extend(dirty.drain());
        #[cfg(feature = "reelback")]
        if physics.is_networked_baryx() {
            work.ordered
                .sort_unstable_by_key(|&e| physics.networked_entity_key(e));
            return;
        }
        work.ordered.sort_unstable_by_key(|&entity| {
            let key = if bodies.contains(entity) {
                EntityOrderKey::new(entity, self.identities.get(entity).ok())
            } else {
                physics.entity_order(entity)
            };
            registration_order(key)
        });
        #[cfg(test)]
        {
            work.scanned_rows = scans.rows;
        }
    }
}
