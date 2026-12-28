use nara_app::{App, CoreStage, FixedTime};
use nara_ecs::ResMut;
use nara_input::*;
use std::time::Duration;
fn request() -> HapticRequest {
    HapticRequest {
        target: HapticTarget::Device(4),
        source: HapticSourceId(8),
        priority: 10,
        strong: 1.,
        weak: 0.,
        duration: Duration::from_millis(50),
    }
}
fn fixture() -> App {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<HapticsMixer>()
        .route_device(4, 1, InputSeatId::PRIMARY, HapticCapability::Available);
    app.add_systems(CoreStage::FixedUpdate, |mut m: ResMut<HapticsMixer>| {
        m.submit(HapticCommand::Play(request()));
    })
    .unwrap();
    app
}
#[test]
fn override_and_speculative_ticks_are_silent_until_settled() {
    let mut app = fixture();
    app.insert_resource(FixedInputOverride::new(1, RecordedActions::default()).unwrap())
        .unwrap();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        app.world()
            .resource::<HapticsMixer>()
            .submissions()
            .is_empty()
    );
    let world = app.world_mut().unwrap();
    world.remove_resource::<FixedInputOverride>();
    let mut m = world.resource_mut::<HapticsMixer>();
    m.set_speculative(true);
    assert!(!m.submit(HapticCommand::Play(request())));
    m.set_speculative(false);
    assert!(m.finish_frame().is_empty());
    let key = ConfirmedHapticId {
        session: 1,
        tick: 1,
        source: request().source,
        ordinal: 1,
        seat: InputSeatId::PRIMARY,
    };
    assert!(m.submit_confirmed_haptic(key, request()));
    assert_eq!(m.finish_frame().len(), 1);
    assert!(!m.submit_confirmed_haptic(key, request()));
    assert!(m.finish_frame().is_empty());
}
#[cfg(feature = "replay")]
#[test]
fn replay_drops_all_device_output() {
    use nara_input::replay::*;
    fn observer(_: &nara_ecs::World) -> Result<ReplayObservation, ReplaySampleError> {
        Ok(ReplayObservation::digest_only([0; 32]))
    }
    let app = || {
        let mut app = fixture();
        app.add_plugin(FixedInputReplayPlugin).unwrap();
        app
    };
    let mut live = app();
    live.world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_recording(observer);
    live.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        live.world().resource::<HapticsMixer>().submissions().len(),
        1
    );
    let log = live
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    let mut playback = app();
    playback
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_playback(log.clone(), observer)
        .unwrap();
    playback.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        playback
            .world()
            .resource::<HapticsMixer>()
            .submissions()
            .is_empty()
    );
    let mut reproduce = app();
    run_app_replay(&mut reproduce, log, ReplayMetadata::default(), observer).unwrap();
    assert!(
        reproduce
            .world()
            .resource::<HapticsMixer>()
            .submissions()
            .is_empty()
    );
}

#[test]
fn confirmed_retry_and_retirement_preserve_the_complete_journal_identity() {
    let mut mixer = HapticsMixer::default();
    let key = ConfirmedHapticId {
        session: u64::MAX,
        tick: 42,
        source: HapticSourceId(u64::MAX),
        ordinal: u32::MAX,
        seat: InputSeatId::PRIMARY,
    };
    assert!(!mixer.submit_confirmed_haptic(key, request()));
    let other_seat = InputSeatId::new(u32::MAX);
    mixer.route_device(7, 1, key.seat, HapticCapability::Available);
    mixer.route_device(8, 1, other_seat, HapticCapability::Available);
    let other_session = ConfirmedHapticId { session: 0, ..key };
    let later = ConfirmedHapticId { tick: 43, ..key };
    for id in [
        key,
        other_session,
        later,
        ConfirmedHapticId {
            seat: other_seat,
            ..key
        },
        ConfirmedHapticId { ordinal: 0, ..key },
        ConfirmedHapticId {
            source: HapticSourceId(0),
            ..key
        },
    ] {
        assert!(mixer.submit_confirmed_haptic(id, request()));
        assert!(!mixer.submit_confirmed_haptic(id, request()));
    }
    assert_eq!(mixer.active_sources(7), 2);
    assert_eq!(mixer.active_sources(8), 1);
    mixer.retire_through(key.session, 42);
    assert!(mixer.submit_confirmed_haptic(key, request()));
    assert!(!mixer.submit_confirmed_haptic(later, request()));
    assert!(!mixer.submit_confirmed_haptic(other_session, request()));
    mixer.retire_session(key.session);
    assert!(mixer.submit_confirmed_haptic(later, request()));
    assert!(!mixer.submit_confirmed_haptic(other_session, request()));
}

#[test]
fn live_backend_stops_after_replay_and_host_settles_before_cleanup() {
    let mut app = fixture();
    let world = app.world_mut().unwrap();
    let mut hardware = Vec::new();
    let id = ConfirmedHapticId {
        session: 3,
        tick: 1,
        source: request().source,
        ordinal: 0,
        seat: InputSeatId::PRIMARY,
    };
    {
        let mut m = world.resource_mut::<HapticsMixer>();
        assert!(m.submit(HapticCommand::Play(request())));
        hardware.extend_from_slice(m.finish_frame());
    }
    world.insert_resource(FixedInputOverride::new(1, RecordedActions::default()).unwrap());
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let world = app.world_mut().unwrap();
    hardware.extend_from_slice(world.resource::<HapticsMixer>().submissions());
    world.remove_resource::<FixedInputOverride>();
    let mut m = world.resource_mut::<HapticsMixer>();
    hardware.extend_from_slice(m.finish_frame());
    assert!(matches!(
        hardware.as_slice(),
        [
            GamepadRumble::Pulse { .. },
            GamepadRumble::Stop { gamepad: Some(4) }
        ]
    ));
    m.set_speculative(true);
    assert!(!m.submit_confirmed_haptic(id, request()));
    m.set_speculative(false);
    m.end_replay_fence();
    assert!(m.submit_confirmed_haptic(id, request()));
    assert!(!m.submit_confirmed_haptic(id, request()));
    assert_eq!(m.finish_frame().len(), 1);
}

#[test]
fn ecs_host_can_settle_in_the_same_fixed_step_before_cleanup() {
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<HapticsMixer>()
        .route_device(4, 1, InputSeatId::PRIMARY, HapticCapability::Available);
    app.insert_resource(FixedInputOverride::new(1, RecordedActions::default()).unwrap())
        .unwrap();
    app.add_systems(CoreStage::FixedUpdate, |world: &mut nara_ecs::World| {
        let id = ConfirmedHapticId {
            session: 7,
            tick: 1,
            source: request().source,
            ordinal: 0,
            seat: InputSeatId::PRIMARY,
        };
        assert!(
            !world
                .resource_mut::<HapticsMixer>()
                .submit_confirmed_haptic(id, request())
        );
        world.remove_resource::<FixedInputOverride>().unwrap();
        let mut mixer = world.resource_mut::<HapticsMixer>();
        mixer.end_replay_fence();
        assert!(mixer.submit_confirmed_haptic(id, request()));
        assert!(!mixer.submit_confirmed_haptic(id, request()));
    })
    .unwrap();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(matches!(
        app.world().resource::<HapticsMixer>().submissions(),
        [GamepadRumble::Pulse {
            gamepad: Some(4),
            ..
        }]
    ));
}
