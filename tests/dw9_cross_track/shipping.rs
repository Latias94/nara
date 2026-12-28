use nara_app::{
    App, AudioLifecycleFact, AudioOutputPhase, AudioRecoveryDirective, LifecycleBridgeError,
    PlatformLifecycleBridge as Bridge, PlatformLifecycleKind as Kind,
};
use nara_audio::{AudioBusId, AudioClip, AudioMixer, AudioPlugin};
use nara_window::*;
use std::{num::NonZeroU64, time::Duration};

fn audible(mixer: &mut AudioMixer) -> bool {
    let mut pcm = [0.; 1024];
    assert!(mixer.render_mock_pcm(&mut pcm));
    pcm.iter().any(|s| s.abs() > 1e-5)
}

#[test]
fn ordered_platform_facts_preserve_audio_ownership_and_seal_shutdown() {
    let mut app = App::new();
    app.add_plugins((WindowPlugin::default(), AudioPlugin::mock()))
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let epoch = world.resource::<AudioMixer>().audio_epoch();
    let mut mixer = world.resource_mut::<AudioMixer>();
    let clip = AudioClip::from_mono_f32(48000, &[0.1; 8192]).unwrap();
    let _voice = mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    assert!(audible(&mut mixer));
    // Last publishes the initial output. First adopts it on the next frame.
    app.update_with_delta(Duration::ZERO).unwrap();
    let machine = app.world().resource::<LifecycleStateMachine>();
    assert_eq!(machine.snapshot(None).audio_epoch, Some(epoch.non_zero()));
    let sequence = machine.sequence();
    for _ in 0..Bridge::CAPACITY {
        let world = app.world_mut().unwrap();
        push_platform_lifecycle_event(world, PlatformLifecycleEvent::Suspended).unwrap();
        push_audio_focus_event(world, AudioFocusState::LostTransient).unwrap();
        push_platform_lifecycle_event(world, PlatformLifecycleEvent::Resumed).unwrap();
        push_audio_focus_event(world, AudioFocusState::Gained).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        let services = app.world().resource::<PlatformServiceState>();
        assert!(services.is_foreground);
        assert_eq!(services.audio_focus, AudioFocusState::Gained);
    }
    let machine = app.world().resource::<LifecycleStateMachine>();
    assert_eq!(machine.sequence() - sequence, 4 * Bridge::CAPACITY as u64);
    assert_eq!(machine.audio().phase, RecoveryPhase::Available);
    assert_eq!(machine.snapshot(None).gpu_epoch, None);
    // Supply only the backend failure. The production consumer must issue the
    // request, and the mock audio owner answers it without replacing its sink.
    app.world_mut()
        .unwrap()
        .resource_mut::<Bridge>()
        .push_audio(AudioLifecycleFact {
            sequence: 2,
            epoch,
            phase: AudioOutputPhase::Failed,
        })
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let machine = app.world().resource::<LifecycleStateMachine>();
    assert_eq!(machine.audio().phase, RecoveryPhase::Backoff);
    let due = machine.audio().next_retry_ms.unwrap();
    app.update_with_delta(Duration::from_millis(due)).unwrap();
    assert_eq!(
        app.world()
            .resource::<LifecycleStateMachine>()
            .audio()
            .phase,
        RecoveryPhase::Requesting
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    let machine = app.world().resource::<LifecycleStateMachine>();
    assert_eq!(machine.audio().phase, RecoveryPhase::Available);
    assert_eq!(machine.snapshot(None).audio_epoch, Some(epoch.non_zero()));
    let world = app.world_mut().unwrap();
    assert!(audible(&mut world.resource_mut::<AudioMixer>()));
    world
        .resource_mut::<Bridge>()
        .push_platform_now(Kind::Closing)
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world.resource::<LifecycleStateMachine>().audio().phase,
        RecoveryPhase::Closed
    );
    assert!(push_audio_focus_event(world, AudioFocusState::Gained).is_err());
    let mut bridge = world.resource_mut::<Bridge>();
    assert_eq!(
        bridge.request_recovery(AudioRecoveryDirective {
            sequence: 999,
            request_serial: NonZeroU64::MIN,
            source_epoch: epoch,
        }),
        Err(LifecycleBridgeError::Closing)
    );
    assert!(
        bridge.pop_platform().is_none()
            && bridge.pop_receipt().is_none()
            && bridge.pop_audio().is_none()
            && bridge.pop_recovery().is_none()
    );
}
