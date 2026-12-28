use nara_app::{
    App, AudioOutputPhase, AudioRecoveryDirective, LifecycleBridgeError,
    PlatformLifecycleBridge as Bridge, PlatformLifecycleKind as Kind,
};
use nara_audio::{AudioBusId, AudioClip, AudioMixer, AudioPlugin};
use nara_window::{LifecycleEvent as Event, *};
use std::{num::NonZeroU64, time::Duration};

struct Output<'a>(&'a AudioMixer);
impl LifecycleEffectSink for Output<'_> {
    fn emit(&mut self, effect: LifecycleEffect) -> Result<(), LifecycleError> {
        match effect {
            LifecycleEffect::AudioFocus(focus) => self.0.emergency_silence(!focus),
            LifecycleEffect::BeginShutdown => self.0.emergency_silence(true),
            _ => {}
        }
        Ok(())
    }
}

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
    let initial = world.resource_mut::<Bridge>().pop_audio().unwrap();
    assert_eq!(initial.phase, AudioOutputPhase::Running);
    assert_eq!(initial.epoch.get(), 1);
    let epoch = initial.epoch.non_zero();
    let mut machine = LifecycleStateMachine::default();
    let mut mixer = world.resource_mut::<AudioMixer>();
    machine
        .apply(
            LifecycleEnvelope {
                sequence: 0,
                observed_ms: 0,
                window_generation: None,
                event: Event::AudioAvailable { epoch },
            },
            &mut Output(&mixer),
        )
        .unwrap();
    let clip = AudioClip::from_mono_f32(48000, &[0.1; 8192]).unwrap();
    let _voice = mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    assert!(audible(&mut mixer));

    // Interleave categories before First publishes their independent message queues.
    push_platform_lifecycle_event(world, PlatformLifecycleEvent::Suspended).unwrap();
    push_audio_focus_event(world, AudioFocusState::LostTransient).unwrap();
    push_platform_lifecycle_event(world, PlatformLifecycleEvent::Resumed).unwrap();
    push_audio_focus_event(world, AudioFocusState::Gained).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let services = app.world().resource::<PlatformServiceState>();
    assert!(services.is_foreground);
    assert_eq!(services.audio_focus, AudioFocusState::Gained);
    let directive = AudioRecoveryDirective {
        sequence: 4,
        request_serial: NonZeroU64::MIN,
        source_epoch: initial.epoch,
    };
    for (i, expected) in [
        Kind::ApplicationSuspended,
        Kind::AudioInterrupted,
        Kind::ApplicationResumed,
        Kind::AudioResumed,
        Kind::Closing,
    ]
    .into_iter()
    .enumerate()
    {
        let mut bridge = app.world_mut().unwrap().resource_mut::<Bridge>();
        if expected == Kind::Closing {
            bridge.push_platform_now(Kind::Closing).unwrap();
        }
        let fact = bridge.pop_platform().unwrap();
        assert_eq!((fact.sequence, fact.kind), (i as u64 + 1, expected));
        let event = match fact.kind {
            Kind::ApplicationSuspended => Event::ApplicationSuspended,
            Kind::ApplicationResumed => Event::ApplicationResumed,
            Kind::AudioInterrupted => Event::AudioInterrupted { epoch },
            Kind::AudioResumed => Event::AudioResumed { epoch },
            Kind::Closing => Event::Close,
            other => panic!("unexpected fact {other:?}"),
        };
        let envelope = LifecycleEnvelope {
            sequence: fact.sequence,
            observed_ms: fact.observed_ms,
            window_generation: None,
            event,
        };
        assert_eq!(
            machine
                .apply(envelope, &mut Output(app.world().resource()))
                .unwrap(),
            TransitionOutcome::Applied
        );
        assert_eq!(machine.snapshot(None).audio_epoch, Some(epoch));
        assert_eq!(machine.snapshot(None).gpu_epoch, None);
        if fact.kind == Kind::AudioResumed {
            app.world_mut()
                .unwrap()
                .resource_mut::<Bridge>()
                .request_recovery(directive)
                .unwrap();
            app.update_with_delta(Duration::ZERO).unwrap();
            let receipt = app
                .world_mut()
                .unwrap()
                .resource_mut::<Bridge>()
                .pop_receipt()
                .unwrap();
            assert_eq!(receipt.request_serial, directive.request_serial);
            assert_eq!(receipt.phase, AudioOutputPhase::Running);
            assert_eq!(receipt.output_epoch, Some(initial.epoch));
        }
        let mut mixer = app.world_mut().unwrap().resource_mut::<AudioMixer>();
        assert_eq!(mixer.audio_epoch(), initial.epoch);
        assert_eq!(
            audible(&mut mixer),
            matches!(expected, Kind::ApplicationSuspended | Kind::AudioResumed)
        );
    }
    assert_eq!(machine.audio().phase, RecoveryPhase::Closed);
    let world = app.world_mut().unwrap();
    assert!(push_audio_focus_event(world, AudioFocusState::Gained).is_err());
    let mut bridge = world.resource_mut::<Bridge>();
    assert_eq!(
        bridge.request_recovery(AudioRecoveryDirective {
            request_serial: NonZeroU64::new(2).unwrap(),
            ..directive
        }),
        Err(LifecycleBridgeError::Closing)
    );
    assert!(bridge.pop_platform().is_none());
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let mut bridge = world.resource_mut::<Bridge>();
    assert!(bridge.pop_receipt().is_none() && bridge.pop_audio().is_none());
    assert!(!audible(&mut world.resource_mut::<AudioMixer>()));
}
