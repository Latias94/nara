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
