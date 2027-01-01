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

#[test]
fn rollback_log_is_required_at_capture_and_rebuilt_on_restore() {
    use nara_app::{FixedCheckpointError, FixedEventLog};
    #[derive(Message, Clone, Debug, PartialEq)]
    struct Event(u8);
    let mut app = App::new();
    app.add_rollback_message::<Event>().unwrap();
    FixedEventLog::install(app.world_mut().unwrap(), 0, vec![Event(7)], vec![Event(8)]).unwrap();
    let saved = app.capture_fixed_timeline().unwrap();
    app.world_mut()
        .unwrap()
        .remove_resource::<FixedEventLog<Event>>()
        .unwrap();
    assert!(matches!(
        app.capture_fixed_timeline(),
        Err(FixedCheckpointError::MissingMessageBuffer { .. })
    ));
    app.restore_fixed_timeline(&saved).unwrap();
    assert_eq!(
        app.world().resource::<FixedEventLog<Event>>().at(0),
        &[Event(7)]
    );
    assert_eq!(
        app.world()
            .resource::<Messages<Event>>()
            .iter_current_update_messages()
            .next(),
        Some(&Event(8))
    );
}

#[test]
fn timeline_capture_rejects_log_from_a_different_fixed_tick() {
    use nara_app::{FixedCheckpointError, FixedEventLog};
    #[derive(Message, Clone, Debug, PartialEq)]
    struct Event(u8);
    let mut app = App::new();
    app.add_rollback_message::<Event>().unwrap();
    app.capture_fixed_timeline().unwrap();
    app.world_mut().unwrap().write_message(Event(1));
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let clock = app.capture_fixed_clock().unwrap();
    let saved = app.capture_fixed_timeline().unwrap();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    app.restore_fixed_clock(clock).unwrap();
    assert!(matches!(
        app.capture_fixed_timeline(),
        Err(FixedCheckpointError::InvalidClockSnapshot(_))
    ));
    app.restore_fixed_timeline(&saved).unwrap();
    app.capture_fixed_timeline().unwrap();
    assert_eq!(
        app.world().resource::<FixedEventLog<Event>>().at(1),
        &[Event(1)]
    );
    let mut candidate = App::new();
    candidate.add_rollback_message::<Event>().unwrap();
    candidate.import_fixed_clock(clock).unwrap();
    FixedEventLog::install(candidate.world_mut().unwrap(), 1, vec![Event(2)], vec![]).unwrap();
    candidate.capture_fixed_timeline().unwrap();
}
