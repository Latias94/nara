use nara_app::{App, FixedMessage, PluginError, SimClock};
use nara_ecs::{Message, Messages, World};

pub(crate) fn register<M: Message + Clone>(app: &mut App) -> Result<&mut App, PluginError> {
    app.add_rollback_message::<FixedMessage<M>>()?
        .add_message::<M>()
}

pub(crate) fn emit<M: Message + Clone>(world: &mut World, clock: SimClock, event: M) {
    if clock == SimClock::Fixed {
        world
            .resource_mut::<Messages<FixedMessage<M>>>()
            .write(FixedMessage(event.clone()));
        // Ordinary frames are forward-only. Simulation-only ticks may be abandoned and replayed.
        if world.contains_resource::<nara_app::FixedSimulation>() {
            return;
        }
    }
    world.resource_mut::<Messages<M>>().write(event);
}
