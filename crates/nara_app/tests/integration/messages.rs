use std::{num::NonZeroU32, time::Duration};

use nara_app::{App, CoreStage, FixedTime, FrameCleanup, FrameCleanupSet, PluginError, RealTime};
use nara_ecs::{
    Commands, IntoScheduleConfigs, Res, ResMut, Resource,
    bevy_ecs::message::{Message, MessageReader, Messages},
};

#[derive(Message)]
struct Pulse(u32);

#[derive(Default, Resource)]
struct Received(Vec<u32>);

#[test]
fn registered_messages_are_available_and_age_once_per_frame() {
    let mut app = App::new();
    app.add_message::<Pulse>()
        .unwrap()
        .add_message::<Pulse>()
        .unwrap()
        .init_resource::<Received>()
        .unwrap()
        .add_systems(
            CoreStage::Update,
            |mut pulses: MessageReader<Pulse>, mut received: ResMut<Received>| {
                received.0.extend(pulses.read().map(|pulse| pulse.0));
            },
        )
        .unwrap()
        .add_systems(
            FrameCleanup,
            (|time: Res<RealTime>, mut commands: Commands| {
                if time.frame == 1 {
                    commands.write_message(Pulse(9));
                }
            })
            .in_set(FrameCleanupSet::Prepare),
        )
        .unwrap();
    app.world_mut().unwrap().write_message(Pulse(7)).unwrap();

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Received>().0, [7]);
    let messages = app.world().resource::<Messages<Pulse>>();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages.iter_current_update_messages().len(), 0);

    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert!(app.world().resource::<Messages<Pulse>>().is_empty());
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<Received>().0, [7]);
}

#[derive(Message)]
struct FramePulse;

#[test]
fn frame_and_fixed_message_buffers_age_on_their_own_cadence() {
    let mut app = App::new();
    app.add_fixed_message::<Pulse>().unwrap();
    app.add_message::<FramePulse>().unwrap();
    assert!(matches!(
        app.add_message::<Pulse>(),
        Err(PluginError::MessageCadenceConflict { .. })
    ));
    assert!(matches!(
        app.add_fixed_message::<FramePulse>(),
        Err(PluginError::MessageCadenceConflict { .. })
    ));
    let world = app.world_mut().unwrap();
    world.write_message(Pulse(7)).unwrap();
    world.write_message(FramePulse).unwrap();

    for _ in 0..10 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    assert!(app.world().resource::<Messages<FramePulse>>().is_empty());
    assert_eq!(app.world().resource::<Messages<Pulse>>().len(), 1);
    app.step_fixed_batch(FixedTime::DEFAULT_TIMESTEP, NonZeroU32::new(2).unwrap())
        .unwrap();
    assert!(app.world().resource::<Messages<Pulse>>().is_empty());
}
