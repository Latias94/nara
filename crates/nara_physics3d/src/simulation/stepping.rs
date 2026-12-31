use crate::events::PhysicsMessages3d;
use nara_app::FixedTime;
use nara_ecs::{
    Commands, DetectChanges, EntityHashSet, Local, Query, Res, ResMut, With,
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
    mut commands: Commands,
    mut locals: Local<StepLocals>,
) -> Result<(), nara_ecs::BevyError> {
    let locals = &mut *locals;
    let mut consumed = ConsumedInputs::default();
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
            &mut consumed,
            &mut locals.events,
            &mut locals.visited,
            &mut locals.vehicles,
        ),
        #[cfg(feature = "baryx")]
        WorldInner3d::Baryx(world) => world
            .step_physics(
                &time,
                &settings,
                &bodies,
                &dirty,
                &area_inputs,
                &mut vehicle_inputs,
                &ancestors,
                &joints,
                &mut messages,
                &mut consumed,
                &mut locals.visited,
                &mut locals.vehicles,
            )
            .map_err(nara_ecs::BevyError::error)?,
    }
    #[cfg(feature = "reelback")]
    if physics.is_networked_baryx() {
        physics
            .networked_step_result()
            .map_err(nara_ecs::BevyError::error)?;
    }
    if !consumed.0.is_empty() {
        commands.queue(move |world: &mut nara_ecs::World| consumed.publish(world));
    }
    Ok(())
}

/// One deferred batch for one-shot inputs that the solver actually committed.
#[derive(Default)]
pub(crate) struct ConsumedInputs(Vec<(nara_ecs::Entity, bool, crate::dynamics::ConsumedImpulses)>);

impl ConsumedInputs {
    pub(crate) fn record(
        &mut self,
        entity: nara_ecs::Entity,
        teleport: bool,
        input: crate::dynamics::ConsumedImpulses,
    ) {
        if teleport || input.center || input.at_point || input.step_force {
            self.0.push((entity, teleport, input));
        }
    }

    fn publish(self, world: &mut nara_ecs::World) {
        for (entity, teleport, input) in self.0 {
            let Ok(mut body) = world.get_entity_mut(entity) else {
                continue;
            };
            if input.center {
                body.insert(crate::ExternalImpulse3d::default());
            }
            if input.at_point {
                body.insert(crate::ExternalImpulseAtPoint3d::default());
            }
            if input.step_force {
                body.insert(crate::StepForce3d::default());
            }
            if teleport {
                body.entry::<nara_app::SpatialDiscontinuity>()
                    .or_default()
                    .into_mut()
                    .bump();
                body.remove::<crate::Teleport3d>();
                world
                    .resource_mut::<PhysicsWorld3d>()
                    .remove_posture_residual(entity);
            }
        }
    }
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

use crate::PhysicsPose3d;
use nara_ecs::bevy_ecs::change_detection::Tick;

/// Stamps distinguish solver writes from new gameplay requests on the next tick.
pub(crate) struct BodyMirror<'a> {
    pub transform_written: &'a mut Option<Tick>,
    pub velocity_written: &'a mut Option<Tick>,
    pub sleeping_written: &'a mut Option<Tick>,
    pub last_velocity: &'a mut Option<Velocity3d>,
    pub sleeping: &'a mut Option<Sleeping3d>,
}
impl BodyOutputItem<'_, '_> {
    pub(crate) fn publish(
        &mut self,
        mirror: BodyMirror<'_>,
        pose: PhysicsPose3d,
        dynamics: Option<(Velocity3d, bool)>,
        retry: Option<PhysicsPose3d>,
    ) -> bool {
        let local = PhysicsPose3d::from_transform(&self.transform);
        let mut changed = false;
        if local != pose && retry.is_none_or(|previous| previous == local) {
            pose.write_transform(&mut self.transform);
            *mirror.transform_written = Some(self.transform.last_changed());
            changed = true;
        }
        if let Some((result, sleeping)) = dynamics {
            if let Some(v) = &mut self.velocity {
                if retry.is_none() || *mirror.last_velocity == Some(**v) {
                    *mirror.last_velocity = Some(result);
                    if **v != result {
                        **v = result;
                        *mirror.velocity_written = Some(v.last_changed());
                        changed = true;
                    }
                }
            } else {
                *mirror.last_velocity = None;
            }
            if let Some(s) = &mut self.sleeping
                && (retry.is_none() || *mirror.sleeping == Some(**s))
            {
                if s.sleeping != sleeping {
                    s.sleeping = sleeping;
                    *mirror.sleeping_written = Some(s.last_changed());
                    changed = true;
                }
                *mirror.sleeping = Some(**s);
            }
        } else {
            *mirror.last_velocity = None;
        }
        changed
    }
}
