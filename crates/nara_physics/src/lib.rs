//! Fixed-step contracts shared by the 2D and 3D physics plugins.

use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet, PluginError};
use nara_ecs::{
    Entity, IntoScheduleConfigs, Res, ResMut, Resource, SystemSet,
    bevy_ecs::{
        self,
        message::{Message, Messages},
    },
};

/// A collider pair began or ended contact or sensor overlap. Pairs use entity order.
/// A stopped pair can refer to a collider that has been despawned. The buffer retains the
/// current and previous frames with fixed steps, including frames that run several ticks.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollisionEvent {
    Started(Entity, Entity),
    Stopped(Entity, Entity),
}

/// Physics systems run in dimension order within [`FixedUpdateSet::Simulate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub enum PhysicsStep {
    TwoD,
    ThreeD,
}

#[derive(Resource, Default)]
struct SharedPhysicsInstalled;

/// Installs the shared collision event lifecycle once when either dimension is enabled.
pub fn install_collision_events(app: &mut App) -> Result<(), PluginError> {
    if app.world().contains_resource::<SharedPhysicsInstalled>() {
        return Ok(());
    }
    app.init_resource::<Messages<CollisionEvent>>()?
        .configure_sets(
            CoreStage::FixedUpdate,
            (PhysicsStep::TwoD, PhysicsStep::ThreeD)
                .chain()
                .in_set(FixedUpdateSet::Simulate),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            advance_events
                .in_set(FixedUpdateSet::Simulate)
                .before(PhysicsStep::TwoD)
                .before(PhysicsStep::ThreeD),
        )?
        .init_resource::<SharedPhysicsInstalled>()?;
    Ok(())
}

fn advance_events(time: Res<FixedTime>, mut collisions: ResMut<Messages<CollisionEvent>>) {
    if time.steps_this_frame() == 1 {
        collisions.update();
    }
}
