use super::*;
use crate::{OneWayPassThrough2d, PhysicsDisablePolicy2d, Velocity2d, events::PhysicsMessages2d};
use nara_app::FixedTime;
use nara_ecs::bevy_ecs::entity::Entities;
use nara_ecs::{Commands, DetectChanges, SystemParam};
#[cfg(feature = "rapier")]
use rapier2d::prelude::RigidBodyHandle;

type SleepPolicies<'w, 's> = Query<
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

#[derive(SystemParam)]
pub(crate) struct DisabledBodies<'w, 's> {
    policies: SleepPolicies<'w, 's>,
    pub(super) membership: Res<'w, Membership>,
}

pub(crate) type DropThroughs<'w, 's> = Query<'w, 's, (Entity, &'static mut OneWayPassThrough2d)>;
pub(crate) type StepQueries<'w, 's> = (
    Query<'w, 's, BodyInput, BodyFilter>,
    DisabledBodies<'w, 's>,
    AreaInputs<'w, 's>,
    DropThroughs<'w, 's>,
);

#[derive(SystemParam)]
pub(crate) struct BackendStepScratch<'w, 's> {
    #[cfg(feature = "rapier")]
    pub(crate) events: Local<'s, RapierEvents>,
    #[cfg(feature = "rapier")]
    pub(crate) areas: Local<'s, AreaScratch>,
    #[cfg(feature = "rapier")]
    pub(crate) ordered: Local<'s, Vec<Entity>>,
    #[cfg(feature = "rapier")]
    pub(crate) parked: Local<'s, Vec<RigidBodyHandle>>,
    pub(crate) warnings: Local<'s, RejectionWarnings>,
    pub(crate) entities: &'w Entities,
}

/// Only built-in Disabled can retain the native handles of an intact body.
pub(crate) fn should_park(
    disabled: &DisabledBodies,
    entity: Entity,
    explicit_body: bool,
    collider: Option<&ColliderSpec>,
) -> bool {
    !disabled.membership.custom_disabled.contains(&entity)
        && disabled
            .policies
            .get(entity)
            .is_ok_and(|(policy, kind, shape, compound)| {
                *policy == PhysicsDisablePolicy2d::Sleep
                    && (!explicit_body || kind)
                    && collider.is_none_or(|spec| match spec {
                        ColliderSpec::Primitive(_) => shape,
                        ColliderSpec::Compound(_) => compound,
                    })
            })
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
    (bodies, disabled, area_inputs, drop_throughs): StepQueries,
    joints: JointInputs,
    mut messages: PhysicsMessages2d<'_>,
    mut commands: Commands,
    mut scratch: BackendStepScratch,
) -> Result<(), nara_ecs::BevyError> {
    let dt = time.delta().as_secs_f32();
    if !positive_finite(dt) {
        #[cfg(feature = "baryx")]
        if let WorldInner2d::Baryx(world) = &mut physics.inner {
            world.discard_standalone_backup();
        }
        return Ok(());
    }
    let physics = &mut *physics;
    let changes = edits.collect(
        physics,
        &disabled.membership,
        &bodies,
        settings.is_changed(),
    );
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner2d::Rapier(world) => {
            world.step_physics(
                changes,
                (bodies, disabled, area_inputs, drop_throughs),
                &joints,
                (&mut messages, &mut commands),
                &mut scratch,
                (settings.default_mode, dt),
            );
        }
        #[cfg(feature = "baryx")]
        WorldInner2d::Baryx(world) => {
            world
                .step_physics(
                    changes,
                    (bodies, disabled, area_inputs, drop_throughs),
                    &joints,
                    (
                        &mut messages,
                        &mut commands,
                        &mut scratch.warnings,
                        scratch.entities,
                    ),
                    (settings.default_mode, dt),
                    #[cfg(feature = "reelback")]
                    time.tick(),
                )
                .map_err(nara_ecs::BevyError::error)?;
        }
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use nara_app::App;

    use super::*;
    use crate::Physics2dPlugin;

    #[test]
    fn two_thousand_static_bodies_and_sleeping_bodies_skip_sparse_writeback() {
        for &backend in TEST_BACKENDS {
            let mut app = App::new();
            app.add_plugin(Physics2dPlugin::with_backend(backend))
                .unwrap();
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
            assert_eq!(
                app.world().resource::<PhysicsWorld2d>().test_counts(),
                (2001, 1, 1)
            );
            for _ in 0..30 {
                app.step_fixed(step).unwrap();
            }
            for _ in 0..8 {
                app.step_fixed(step).unwrap();
                let physics = app.world().resource::<PhysicsWorld2d>();
                assert!(match &physics.inner {
                    #[cfg(feature = "rapier")]
                    WorldInner2d::Rapier(w) =>
                        w.native.bodies[w.body_handle(sleeper).unwrap()].is_sleeping(),
                    #[cfg(feature = "baryx")]
                    WorldInner2d::Baryx(w) => w.test_sleeping(sleeper),
                });
                assert_eq!(physics.test_counts(), (0, 0, 0));
            }

            let world = app.world_mut().unwrap();
            let physics = world.resource::<PhysicsWorld2d>();
            let last_tick = world.resource::<FixedTime>().tick();
            let saved = physics.capture_checkpoint();
            world
                .resource_mut::<PhysicsWorld2d>()
                .restore_checkpoint(&saved);
            world.entity_mut(sleeper).insert(RigidBody2d::Static);
            app.step_fixed(step).unwrap();
            let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
            assert_eq!(physics.test_body(sleeper).1.pose.tick, last_tick);
            assert_eq!(physics.test_counts().1, 0);
        }
    }
}
