use crate::events::PhysicsMessages3d;
use nara_app::FixedTime;
use nara_ecs::{
    Commands, EntityHashSet, Local, Query, Res, ResMut, With,
    bevy_ecs::{self, query::QueryData},
};
use nara_physics::PhysicsInterpolationSettings;
use nara_scene::spatial::Transform;

use crate::{
    RigidBody3d, Sleeping3d, Velocity3d, backend::WorldInner3d, joint::JointInputs,
    vehicle::VehicleInputs,
};

#[cfg(feature = "rapier")]
use super::events::RapierEvents;
use super::{
    PhysicsWorld3d,
    areas::AreaInputs,
    bodies::{BodyFilter, BodyInput},
    dirty::DirtyBodies,
    hierarchy::SpatialAncestors,
};
use crate::vehicle::VehicleStep;

#[derive(Default)]
pub(crate) struct StepLocals {
    #[cfg(feature = "rapier")]
    events: RapierEvents,
    visited: EntityHashSet,
    vehicles: VehicleStep,
}

#[allow(clippy::too_many_arguments)]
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
    (teleports, mut commands): (Query<nara_ecs::Entity, With<crate::Teleport3d>>, Commands),
    mut locals: Local<StepLocals>,
) -> Result<(), nara_ecs::BevyError> {
    let locals = &mut *locals;
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner3d::Rapier(world) => world.step_physics(
            &time,
            &settings,
            &bodies,
            &dirty,
            &area_inputs,
            &mut vehicle_inputs,
            &ancestors,
            &joints,
            &mut messages,
            &mut commands,
            &mut locals.events,
            &mut locals.visited,
            &mut locals.vehicles,
        ),
        #[cfg(feature = "baryx")]
        WorldInner3d::Baryx(world) => world.step_physics(
            &time,
            &settings,
            &bodies,
            &dirty,
            &area_inputs,
            &mut vehicle_inputs,
            &ancestors,
            &joints,
            &mut messages,
            &mut commands,
            &mut locals.visited,
            &mut locals.vehicles,
        ),
    }
    // Backends consume the marker only on success. Run after their deferred removals.
    for entity in &teleports {
        commands.queue(move |world: &mut nara_ecs::World| {
            if world.get::<crate::Teleport3d>(entity).is_none() {
                world
                    .resource_mut::<PhysicsWorld3d>()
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

#[derive(QueryData)]
#[query_data(mutable)]
pub(crate) struct BodyOutput {
    pub(crate) transform: &'static mut Transform,
    pub(crate) velocity: Option<&'static mut Velocity3d>,
    pub(crate) sleeping: Option<&'static mut Sleeping3d>,
}

pub(crate) fn write_back_dynamic_state(
    time: Res<FixedTime>,
    mut physics: ResMut<PhysicsWorld3d>,
    mut state: Query<BodyOutput, With<RigidBody3d>>,
) {
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner3d::Rapier(world) => world.write_back_dynamic_state(&time, &mut state),
        #[cfg(feature = "baryx")]
        WorldInner3d::Baryx(world) => world.write_back_dynamic_state(&time, &mut state),
    }
}
