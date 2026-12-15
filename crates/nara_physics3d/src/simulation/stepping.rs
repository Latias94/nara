use crate::events::PhysicsMessages3d;
use bevy_ecs::{
    change_detection::DetectChanges,
    entity::EntityHashSet,
    error::warn,
    prelude::{Commands, Entity, Local, Query, Res, ResMut, With},
    query::QueryData,
    world::EntityWorldMut,
};
use nara_app::{FixedTime, SpatialDiscontinuity};
use nara_physics::PhysicsInterpolationSettings;
use nara_scene::{EntityOrderKey, spatial::Transform3d};
use rapier3d::prelude::RigidBodyType;

use crate::{
    ExternalImpulse3d, ExternalImpulseAtPoint3d, PhysicsPose3d, RigidBody3d, Sleeping3d,
    StepForce3d, Teleport3d, Velocity3d,
    joint::JointInputs,
    vehicle::{VehicleInputs, VehicleStep, refresh_vehicle_queries},
};

use super::{
    PhysicsWorld3d,
    areas::AreaInputs,
    bodies::{BodyFilter, BodyInput},
    dirty::DirtyBodies,
    events::RapierEvents,
    hierarchy::SpatialAncestors,
    registration_order,
};

pub(crate) fn step_physics(
    (time, settings, mut physics): (
        Res<FixedTime>,
        Res<PhysicsInterpolationSettings>,
        ResMut<PhysicsWorld3d>,
    ),
    (bodies, dirty, area_inputs, mut vehicle_inputs): (
        Query<BodyInput, BodyFilter>,
        Res<DirtyBodies>,
        AreaInputs,
        VehicleInputs,
    ),
    ancestors: SpatialAncestors,
    joints: JointInputs,
    mut messages: PhysicsMessages3d<'_>,
    mut commands: Commands,
    (mut events, mut visited, mut vehicles): (
        Local<RapierEvents>,
        Local<EntityHashSet>,
        Local<VehicleStep>,
    ),
) {
    let physics = &mut *physics;
    for entity in physics.written.drain(..) {
        if let Some(entry) = physics.bodies.get_mut(&entity) {
            entry.transform_written = None;
            entry.velocity_written = None;
            entry.sleeping_written = None;
        }
    }
    physics.initialized = true;
    #[cfg(test)]
    {
        physics.bodies_synced_last_tick = 0;
        physics.body_rows_scanned_last_tick = dirty.scanned_rows;
    }
    for &entity in &dirty.ordered {
        if !bodies.contains(entity) {
            physics.retire(entity);
        }
    }
    for &entity in &dirty.ordered {
        let Ok(input) = bodies.get(entity) else {
            continue;
        };
        let teleport = input.teleport;
        #[cfg(test)]
        {
            physics.bodies_synced_last_tick += 1;
        }
        match physics.synchronize(input, &ancestors, &mut visited, settings.default_mode) {
            Ok(consumed) => {
                physics.errors.remove(&entity);
                if physics
                    .body_handle(entity)
                    .is_some_and(|handle| !physics.native.bodies[handle].is_fixed())
                {
                    physics.writeback.push(entity);
                }
                if teleport {
                    commands.entity(entity).queue_handled(
                        |mut body: EntityWorldMut| {
                            body.entry::<SpatialDiscontinuity>()
                                .and_modify(|mut discontinuity| discontinuity.bump())
                                .or_insert_with(|| {
                                    let mut discontinuity = SpatialDiscontinuity::default();
                                    discontinuity.bump();
                                    discontinuity
                                });
                            body.remove::<Teleport3d>();
                        },
                        warn,
                    );
                }
                if consumed.center {
                    commands.entity(entity).insert(ExternalImpulse3d::default());
                }
                if consumed.at_point {
                    commands
                        .entity(entity)
                        .insert(ExternalImpulseAtPoint3d::default());
                }
                if consumed.step_force {
                    commands.entity(entity).insert(StepForce3d::default());
                }
            }
            Err(error) => {
                physics.retire(entity);
                physics.errors.insert(entity, error);
            }
        }
    }
    physics.reconcile_ecs = false;
    let entries = &physics.bodies;
    physics
        .joints
        .synchronize(&mut physics.native, &joints, |entity| {
            entries.get(&entity).map(|entry| entry.handle)
        });

    let areas = physics.active_areas(&area_inputs);
    let dt = time.delta().as_secs_f32();
    physics.native.integration_parameters.dt = dt;
    physics.apply_areas(&areas, area_inputs.origin_y(), &mut messages.areas);
    if vehicles.collect(physics, &mut vehicle_inputs) {
        let changed = dirty
            .ordered
            .iter()
            .filter_map(|entity| Some(physics.bodies.get(entity)?.collider.as_ref()?.handle));
        refresh_vehicle_queries(&mut physics.native, changed);
        vehicles.apply(physics, &mut vehicle_inputs, dt);
    }
    physics.native.step_with_events(&(), events.handler());
    vehicles.restore(&mut physics.native);
    physics.areas.restore_authored(&mut physics.native);
    if !areas.is_empty() {
        physics.finish_areas(&areas, &mut messages.areas);
    }
    events.publish(physics, &mut messages);
    physics.forget_removed_colliders();
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(crate) struct BodyOutput {
    transform: &'static mut Transform3d,
    velocity: Option<&'static mut Velocity3d>,
    sleeping: Option<&'static mut Sleeping3d>,
}

pub(crate) fn write_back_dynamic_state(
    time: Res<FixedTime>,
    mut physics: ResMut<PhysicsWorld3d>,
    mut state: Query<BodyOutput, With<RigidBody3d>>,
) {
    let PhysicsWorld3d {
        native,
        bodies,
        awake,
        writeback,
        written: pending_stamps,
        velocity_kinematics,
        moving_bodies,
        ..
    } = &mut *physics;
    // Expire the previous sample even for a sleeping body skipped by sparse writeback.
    // Reconciliation after rewind may visit that body again without any actual motion.
    for entity in moving_bodies.drain(..) {
        if let Some(entry) = bodies.get_mut(&entity) {
            entry.pose.previous = entry.pose.current;
            entry.pose.tick = 0;
        }
    }
    writeback.append(awake);
    awake.extend(native.islands.active_bodies().filter_map(|handle| {
        let body = native.bodies.get(handle)?;
        (body.is_dynamic() && !body.is_sleeping()).then(|| Entity::from_bits(body.user_data as u64))
    }));
    writeback.extend(awake.iter().copied());
    writeback.extend(velocity_kinematics.iter().copied());
    writeback.sort_unstable_by_key(|&entity| {
        let order = bodies
            .get(&entity)
            .map_or(EntityOrderKey::Runtime(entity), |entry| entry.order);
        registration_order(order)
    });
    writeback.dedup();
    #[cfg(test)]
    let mut written = 0;
    for entity in writeback.drain(..) {
        let Some(entry) = bodies.get_mut(&entity) else {
            continue;
        };
        let body = &native.bodies[entry.handle];
        let Ok(mut output) = state.get_mut(entity) else {
            continue;
        };
        let local = PhysicsPose3d::from_transform(&output.transform);
        if body.body_type() == RigidBodyType::KinematicPositionBased {
            if entry.pose.commit(local, time.tick()) {
                moving_bodies.push(entity);
            }
        } else if !body.is_fixed() {
            #[cfg(test)]
            {
                written += 1;
            }
            let pose = PhysicsPose3d::from_native(body.position());
            if entry.pose.commit(pose, time.tick()) {
                moving_bodies.push(entity);
            }
            let pose_changed = local != pose;
            if pose_changed {
                pose.write_transform(&mut output.transform);
                entry.transform_written = Some(output.transform.last_changed());
            }
            let mut velocity_changed = false;
            entry.last_velocity = None;
            if body.is_dynamic()
                && let Some(mut velocity) = output.velocity
            {
                let result = Velocity3d::from_native(body);
                entry.last_velocity = Some(result);
                if *velocity != result {
                    *velocity = result;
                    entry.velocity_written = Some(velocity.last_changed());
                    velocity_changed = true;
                }
            }
            let mut sleep_changed = false;
            if body.is_dynamic()
                && let Some(ref mut state) = output.sleeping
            {
                let sleeping = body.is_sleeping();
                if state.sleeping != sleeping {
                    state.sleeping = sleeping;
                    entry.sleeping_written = Some(state.last_changed());
                    sleep_changed = true;
                }
                entry.sleeping = Some(**state);
            }
            if pose_changed || velocity_changed || sleep_changed {
                pending_stamps.push(entity);
            }
        }
    }
    #[cfg(test)]
    {
        physics.bodies_written_back_last_tick = written;
    }
}
