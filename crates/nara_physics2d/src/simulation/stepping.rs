use super::*;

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
    mut physics: ResMut<PhysicsWorld2d>,
    (bodies, area_inputs, mut drop_throughs): (
        Query<BodyInput, BodyFilter>,
        AreaInputs,
        Query<(Entity, &mut OneWayPassThrough2d)>,
    ),
    joints: Query<(Entity, &Joint2d, Option<&EntityIdentity>)>,
    mut messages: PhysicsMessages2d<'_>,
    mut commands: Commands,
    (mut events, mut ordered, mut warnings, entities): (
        Local<RapierEvents>,
        Local<Vec<Entity>>,
        Local<RejectionWarnings>,
        &Entities,
    ),
) {
    let physics = &mut *physics;
    physics.errors.clear();
    ordered.extend(
        physics
            .bodies
            .keys()
            .filter(|&&entity| !bodies.contains(entity)),
    );
    ordered.sort_unstable_by_key(|&entity| registration_order(physics.body_order_key(entity)));
    for entity in ordered.drain(..) {
        physics.retire_body(entity);
    }
    ordered.extend(bodies.iter().map(|input| input.entity));
    ordered.sort_unstable_by_key(|&entity| {
        registration_order(
            bodies
                .get(entity)
                .expect("collected body input")
                .order_key(),
        )
    });
    for entity in ordered.drain(..) {
        let Ok(input) = bodies.get(entity) else {
            continue;
        };
        let teleport = input.teleport;
        match physics.synchronize(input, settings.default_mode) {
            Ok(consumed) => {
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

    physics.synchronize_joints(&joints, &mut ordered);
    let dt = time.delta().as_secs_f32();
    let passes: BTreeMap<_, _> = drop_throughs
        .iter()
        .filter(|(_, pass)| pass.requested())
        .collect();
    if physics.one_way.has_surfaces() {
        ordered.extend(passes.keys().copied());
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
    let areas = physics.active_areas(&area_inputs);
    physics.apply_areas(&areas, &mut messages.areas);
    physics.step_native(dt, &passes, events.handler());
    physics.areas.restore_authored(&mut physics.native);
    if !areas.is_empty() {
        physics.finish_areas(&areas, &mut messages.areas);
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
    mut state: Query<(&mut Transform2d, Option<&mut Velocity2d>), With<RigidBody2d>>,
) {
    let physics = &mut *physics;
    physics.moving_bodies.clear();
    for (&entity, entry) in &mut physics.bodies {
        let body = &physics.native.bodies[entry.handle];
        if !body.is_fixed()
            && let Ok((mut transform, velocity)) = state.get_mut(entity)
        {
            let local = PhysicsPose2d::from_transform(&transform);
            let pose = if body.body_type() != RigidBodyType::KinematicPositionBased {
                let pose = PhysicsPose2d::from_native(body.position());
                if local != pose {
                    pose.write_transform(&mut transform);
                }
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
                local
            };
            if entry.pose.commit(pose, time.tick()) {
                physics.moving_bodies.push(entity);
            }
        }
    }
}
