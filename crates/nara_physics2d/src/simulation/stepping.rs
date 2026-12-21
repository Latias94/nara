use super::*;
use nara_ecs::{DetectChanges, DetectChangesMut};

type DisabledBodies<'w, 's> = Query<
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

type DropThroughs<'w, 's> = Query<'w, 's, (Entity, &'static mut OneWayPassThrough2d)>;
type StepQueries<'w, 's> = (
    Query<'w, 's, BodyInput, BodyFilter>,
    DisabledBodies<'w, 's>,
    AreaInputs<'w, 's>,
    DropThroughs<'w, 's>,
);
type StepScratch<'w, 's> = (
    Local<'s, RapierEvents>,
    Local<'s, areas::AreaScratch>,
    Local<'s, Vec<Entity>>,
    Local<'s, Vec<RigidBodyHandle>>,
    Local<'s, RejectionWarnings>,
    &'w Entities,
);

// Keep the solver's runtime fallback in ECS index order, including slot reuse.
pub(super) fn registration_order(key: BodyOrder) -> (Option<u32>, BodyOrder) {
    let index = match key.0 {
        EntityOrderKey::Authored(_) => None,
        EntityOrderKey::Runtime(entity) => Some(entity.index_u32()),
    };
    (index, key)
}

pub(crate) fn step_physics(
    (time, settings): (Res<FixedTime>, Res<PhysicsInterpolationSettings>),
    (mut physics, mut edits): (ResMut<PhysicsWorld2d>, dirty::BodyEdits),
    (bodies, disabled, area_inputs, mut drop_throughs): StepQueries,
    joints: JointInputs,
    mut messages: PhysicsMessages2d<'_>,
    mut commands: Commands,
    (mut events, mut areas, mut ordered, mut parked, mut warnings, entities): StepScratch,
) {
    let physics = &mut *physics;
    let changes = edits.collect(physics, &bodies, settings.is_changed());
    #[cfg(test)]
    {
        physics.synced_last_tick = 0;
    }
    physics.synchronized = true;
    physics.errors.clear();
    for (present, entity) in changes {
        if !present {
            let entry = &physics.bodies[&entity];
            let park = disabled
                .get(entity)
                .is_ok_and(|(policy, kind, shape, compound)| {
                    *policy == PhysicsDisablePolicy2d::Sleep
                        && (!entry.explicit_body || kind)
                        && entry
                            .collider
                            .as_ref()
                            .is_none_or(|collider| match &collider.spec {
                                ColliderSpec::Primitive(_) => shape,
                                ColliderSpec::Compound(_) => compound,
                            })
                });
            if !park {
                physics.retire_body(entity);
            } else if !entry.parked {
                parked.push(entry.handle);
                physics.park_body(entity);
            }
            continue;
        }
        let Ok(input) = bodies.get(entity) else {
            continue;
        };
        #[cfg(test)]
        {
            physics.synced_last_tick += 1;
        }
        let teleport = input.teleport;
        match physics.synchronize(input, settings.default_mode) {
            Ok(consumed) => {
                if physics
                    .body_handle(entity)
                    .is_some_and(|handle| !physics.native.bodies[handle].is_fixed())
                {
                    physics.writeback.push(entity);
                }
                if teleport {
                    commands.entity(entity).remove::<Teleport2d>();
                }
                if consumed.center {
                    commands.entity(entity).insert(ExternalImpulse2d::default());
                }
                if consumed.at_point {
                    commands
                        .entity(entity)
                        .insert(ExternalImpulseAtPoint2d::default());
                }
            }
            Err(error) => {
                physics.retire_body(entity);
                physics.errors.insert(entity, error);
            }
        }
    }

    physics.apply_character_pushes();
    physics.synchronize_joints(&joints, &mut ordered);
    let dt = time.delta().as_secs_f32();
    if physics.one_way.has_surfaces() {
        ordered.extend(
            drop_throughs
                .iter()
                .filter_map(|(entity, pass)| pass.requested().then_some(entity)),
        );
        ordered.sort_unstable_by_key(|&entity| physics.body_order_key(entity));
        for entity in ordered.drain(..) {
            if let Some(handle) = physics.body_handle(entity) {
                let body = &mut physics.native.bodies[handle];
                if body.is_dynamic() && body.is_sleeping() {
                    body.wake_up(true);
                }
            }
        }
    }
    physics.active_areas(&area_inputs, &mut areas.active);
    physics.apply_areas(&mut areas, &mut messages.areas);
    // The query already indexes entities. Borrow it until Rapier returns instead
    // of rebuilding a pass-through map from the same data each tick.
    physics.step_native(
        dt,
        &|body| drop_throughs.get(body).ok().map(|(_, pass)| pass),
        events.handler(),
    );
    // Removing a contact wakes both parents in Rapier, including the disabled endpoint.
    for handle in parked.drain(..) {
        if !physics.native.bodies[handle].is_sleeping() {
            physics.native.bodies[handle].sleep();
        }
    }
    physics.areas.restore_authored(&mut physics.native);
    if !areas.active.is_empty() {
        physics.finish_areas(&areas.active, &mut messages.areas);
    }
    let passages = physics.one_way.finish_step(&physics.native, entities);
    for (entity, mut pass) in &mut drop_throughs {
        if !pass.remaining_seconds.is_finite() {
            physics
                .errors
                .entry(entity)
                .or_insert(PhysicsError2d::InvalidOneWayPassThrough);
            pass.remaining_seconds = 0.0;
        }
        let remaining = (pass.remaining_seconds - dt).max(0.0);
        if pass.remaining_seconds != remaining {
            pass.remaining_seconds = remaining;
        }
        if pass
            .ignored_platforms
            .iter()
            .any(|&platform| passages.ended(entity, platform))
        {
            pass.ignored_platforms
                .retain(|&platform| !passages.ended(entity, platform));
        }
    }
    warnings
        .0
        .retain(|entity| physics.body_error(*entity).is_some());
    for (&entity, &error) in &physics.errors {
        warnings.report(entity, "body input", error);
    }
    for (&entity, &error) in &physics.areas.errors {
        if !physics.errors.contains_key(&entity) {
            warnings.report(entity, "area input", error);
        }
    }
    events.publish(physics, &mut messages);
    physics.forget_removed_colliders();
}

pub(crate) fn write_back_dynamic_state(
    time: Res<FixedTime>,
    mut physics: ResMut<PhysicsWorld2d>,
    mut state: Query<(&mut Transform, Option<&mut Velocity2d>), With<RigidBody2d>>,
) {
    let PhysicsWorld2d {
        native,
        bodies,
        awake,
        writeback,
        velocity_kinematics,
        moving_bodies,
        committed_tick,
        ..
    } = &mut *physics;
    *committed_tick = time.tick();
    for entity in moving_bodies.drain(..) {
        if let Some(entry) = bodies.get_mut(&entity)
            && !entry.parked
            && !native.bodies[entry.handle].is_fixed()
        {
            entry.pose.previous = entry.pose.current;
        }
    }
    let active = native.islands.active_bodies().filter_map(|handle| {
        let body = native.bodies.get(handle)?;
        (body.is_dynamic() && !body.is_sleeping()).then(|| Entity::from_bits(body.user_data as u64))
    });
    nara_physics::collect_writeback_candidates(
        writeback,
        awake,
        active,
        velocity_kinematics,
        |entity| {
            let order = bodies
                .get(&entity)
                .map_or((EntityOrderKey::Runtime(entity), None), |entry| entry.order);
            (registration_order(order), entity)
        },
    );
    #[cfg(test)]
    let (mut written, candidates) = (0, writeback.len());
    for entity in writeback.drain(..) {
        let Some(entry) = bodies.get_mut(&entity) else {
            continue;
        };
        let body = &native.bodies[entry.handle];
        if !entry.parked
            && !body.is_fixed()
            && let Ok((mut transform, velocity)) = state.get_mut(entity)
        {
            #[cfg(test)]
            {
                written += 1;
            }
            let pose = if body.body_type() != RigidBodyType::KinematicPositionBased {
                let pose = PhysicsPose2d::from_native(body.position());
                if pose != entry.pose.current || !same_planar_pose(&transform, &entry.accepted) {
                    let mut snapshot = *transform;
                    pose.write_transform(&mut snapshot);
                    if transform.set_if_neq(snapshot) {
                        entry.written = Some(TransformWrite {
                            snapshot,
                            tick: transform.last_changed(),
                        });
                    }
                }
                entry.accepted = *transform;
                entry.local_target = pose;
                if body.is_dynamic()
                    && let Some(mut velocity) = velocity
                {
                    let result = Velocity2d::from_native(body);
                    if *velocity != result {
                        *velocity = result;
                    }
                }
                pose
            } else {
                entry.local_target
            };
            if entry.pose.commit(pose, time.tick()) {
                moving_bodies.push(entity);
            }
        }
    }
    #[cfg(test)]
    {
        physics.written_back_last_tick = written;
        physics.writeback_candidates_last_tick = candidates;
    }
}

#[cfg(test)]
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
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert_eq!(physics.synced_last_tick, 2_001);
        assert_eq!(physics.writeback_candidates_last_tick, 1);
        assert_eq!(physics.written_back_last_tick, 1);
        for _ in 0..30 {
            app.step_fixed(step).unwrap();
        }
        for _ in 0..8 {
            app.step_fixed(step).unwrap();
            let physics = app.world().resource::<PhysicsWorld2d>();
            assert!(physics.native.bodies[physics.body_handle(sleeper).unwrap()].is_sleeping());
            assert_eq!(physics.synced_last_tick, 0);
            assert_eq!(physics.writeback_candidates_last_tick, 0);
            assert_eq!(physics.written_back_last_tick, 0);
        }

        let world = app.world_mut().unwrap();
        let physics = world.resource::<PhysicsWorld2d>();
        let last_tick = physics.committed_tick;
        let saved = physics.capture_checkpoint();
        world
            .resource_mut::<PhysicsWorld2d>()
            .restore_checkpoint(&saved);
        world.entity_mut(sleeper).insert(RigidBody2d::Static);
        app.step_fixed(step).unwrap();
        let physics = app.world().resource::<PhysicsWorld2d>();
        assert_eq!(physics.bodies[&sleeper].pose.tick, last_tick);
        assert_eq!(physics.writeback_candidates_last_tick, 0);
    }
}
