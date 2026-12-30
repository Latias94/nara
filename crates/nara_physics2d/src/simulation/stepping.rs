use super::*;
use crate::{OneWayPassThrough2d, PhysicsDisablePolicy2d, Velocity2d, events::PhysicsMessages2d};
use nara_app::FixedTime;
#[cfg(feature = "rapier")]
use nara_ecs::bevy_ecs::entity::Entities;
use nara_ecs::{Commands, DetectChanges, SystemParam};
#[cfg(feature = "rapier")]
use rapier2d::prelude::RigidBodyHandle;

pub(crate) type DisabledBodies<'w, 's> = Query<
    'w,
    's,
    (
        &'static PhysicsDisablePolicy2d,
        Has<RigidBody2d>,
        Has<Collider2d>,
        Has<CompoundCollider2d>,
    ),
    With<nara_ecs::Disabled>,
>;

pub(crate) type DropThroughs<'w, 's> = Query<'w, 's, (Entity, &'static mut OneWayPassThrough2d)>;
type StepQueries<'w, 's> = (
    Query<'w, 's, BodyInput, BodyFilter>,
    DisabledBodies<'w, 's>,
    AreaInputs<'w, 's>,
    DropThroughs<'w, 's>,
);

#[cfg(feature = "rapier")]
#[derive(SystemParam)]
pub(crate) struct BackendStepScratch<'w, 's> {
    events: Local<'s, RapierEvents>,
    areas: Local<'s, AreaScratch>,
    ordered: Local<'s, Vec<Entity>>,
    parked: Local<'s, Vec<RigidBodyHandle>>,
    warnings: Local<'s, RejectionWarnings>,
    entities: &'w Entities,
}

#[cfg(not(feature = "rapier"))]
#[derive(SystemParam)]
pub(crate) struct BackendStepScratch<'w, 's> {
    warnings: Local<'s, RejectionWarnings>,
    _marker: std::marker::PhantomData<&'w ()>,
}

// Keep the solver's runtime fallback in ECS index order, including slot reuse.
pub(crate) fn registration_order(key: BodyOrder) -> (Option<u32>, BodyOrder) {
    let index = match key.0 {
        EntityOrderKey::Authored(_) => None,
        EntityOrderKey::Runtime(entity) => Some(entity.index_u32()),
    };
    (index, key)
}

pub(crate) fn step_physics(
    (time, settings): (
        Res<FixedTime>,
        Res<nara_physics::PhysicsInterpolationSettings>,
    ),
    (mut physics, mut edits): (ResMut<PhysicsWorld2d>, dirty::BodyEdits),
    (bodies, disabled, area_inputs, mut drop_throughs): StepQueries,
    joints: JointInputs,
    mut messages: PhysicsMessages2d<'_>,
    (teleports, mut commands): (Query<nara_ecs::Entity, With<crate::Teleport2d>>, Commands),
    mut scratch: BackendStepScratch,
) -> Result<(), nara_ecs::BevyError> {
    let physics = &mut *physics;
    let changes = edits.collect(physics, &bodies, settings.is_changed());
    let dt = time.delta().as_secs_f32();
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner2d::Rapier(world) => {
            world.step_physics(
                changes,
                &bodies,
                &disabled,
                &area_inputs,
                &mut drop_throughs,
                &joints,
                &mut messages,
                &mut commands,
                &mut scratch.events,
                &mut scratch.areas,
                &mut scratch.ordered,
                &mut scratch.parked,
                &mut scratch.warnings,
                scratch.entities,
                settings.default_mode,
                dt,
            );
        }
        #[cfg(feature = "baryx")]
        WorldInner2d::Baryx(world) => {
            world.step_physics(
                changes,
                &bodies,
                &disabled,
                &area_inputs,
                &mut drop_throughs,
                &joints,
                &mut messages,
                &mut commands,
                &mut scratch.warnings,
                settings.default_mode,
                dt,
                #[cfg(feature = "reelback")]
                time.tick(),
            );
        }
    }
    // Backends consume the marker only on success. Run after their deferred removals.
    for entity in &teleports {
        commands.queue(move |world: &mut nara_ecs::World| {
            if world.get::<crate::Teleport2d>(entity).is_none() {
                world
                    .resource_mut::<PhysicsWorld2d>()
                    .remove_posture_residual(entity);
            }
        });
    }
    #[cfg(feature = "reelback")]
    if physics.is_networked_baryx() {
        physics
            .networked_step_result()
            .map_err(nara_ecs::BevyError::error)?;
    }
    Ok(())
}

pub(crate) fn write_back_dynamic_state(
    time: Res<FixedTime>,
    mut physics: ResMut<PhysicsWorld2d>,
    mut state: Query<(&mut Transform, Option<&mut Velocity2d>), With<RigidBody2d>>,
) {
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner2d::Rapier(world) => world.write_back_dynamic_state(time.tick(), &mut state),
        #[cfg(feature = "baryx")]
        WorldInner2d::Baryx(world) => world.write_back_dynamic_state(&time, &mut state),
    }
}

#[cfg(all(test, feature = "rapier"))]
#[path = "pooling_tests.rs"]
mod pooling_tests;

#[cfg(all(test, feature = "rapier"))]
mod tests {
    use std::time::Duration;

    use nara_app::App;

    use super::*;
    use crate::Physics2dPlugin;

    #[test]
    fn two_thousand_static_bodies_and_sleeping_bodies_skip_sparse_writeback() {
        let mut app = App::new();
        app.add_plugin(Physics2dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let ball = Collider2d::Circle { radius: 0.5 };
        world.spawn_batch((0..2_000).map(|index| {
            (
                RigidBody2d::Static,
                ball.clone(),
                Transform::from_xy(index as f32 * 4.0, 0.0),
            )
        }));
        let sleeper = world
            .spawn((
                RigidBody2d::Dynamic,
                ball,
                Transform::from_xy(0.0, 8.0),
                Velocity2d::default(),
            ))
            .id();
        let step = Duration::from_millis(50);
        app.step_fixed(step).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>().as_rapier();
        assert_eq!(physics.synced_last_tick, 2_001);
        assert_eq!(physics.writeback_candidates_last_tick, 1);
        assert_eq!(physics.written_back_last_tick, 1);
        for _ in 0..30 {
            app.step_fixed(step).unwrap();
        }
        for _ in 0..8 {
            app.step_fixed(step).unwrap();
            let physics = app.world().resource::<PhysicsWorld2d>().as_rapier();
            assert!(physics.native.bodies[physics.body_handle(sleeper).unwrap()].is_sleeping());
            assert_eq!(physics.synced_last_tick, 0);
            assert_eq!(physics.writeback_candidates_last_tick, 0);
            assert_eq!(physics.written_back_last_tick, 0);
        }

        let world = app.world_mut().unwrap();
        let physics = world.resource::<PhysicsWorld2d>();
        let last_tick = physics.as_rapier().committed_tick;
        let saved = physics.capture_checkpoint();
        world
            .resource_mut::<PhysicsWorld2d>()
            .restore_checkpoint(&saved);
        world.entity_mut(sleeper).insert(RigidBody2d::Static);
        app.step_fixed(step).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>().as_rapier();
        assert_eq!(physics.bodies[&sleeper].pose.tick, last_tick);
        assert_eq!(physics.writeback_candidates_last_tick, 0);
    }
}
