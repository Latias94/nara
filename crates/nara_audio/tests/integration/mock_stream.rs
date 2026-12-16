use std::time::Duration;
#[cfg(any(feature = "device", feature = "cooked"))]
use std::time::Instant;

use nara_app::{App, RuntimeTimeSettings};
use nara_audio::prelude::{
    AudioBusId, AudioBusMeter, AudioError, AudioMixer, AudioPlugin, AudioStream, AudioStreamError,
    AudioStreamFormat, AudioStreamOptions, AudioStreamPlayback, AudioStreamPlayer,
    AudioStreamSettings, PlaybackState,
};

#[cfg(feature = "device")]
#[test]
#[ignore = "requires a working default audio output"]
fn native_device_advances_streams_and_honors_bus_pause() {
    use nara_audio::AudioOutput;

    let mut mixer = AudioMixer::new().unwrap();
    assert_eq!(
        mixer.output(),
        AudioOutput::Device,
        "{:?}",
        mixer.device_error()
    );
    let mut settings = looping(4, 4, 145);
    settings.volume = 0.08;
    let mut playback = mixer
        .play_stream(&opus(), &AudioBusId::BGM, settings)
        .unwrap();
    wait_for_device("device did not render the stream", || {
        let meter = bgm_meter(&mixer);
        meter.peak_left.max(meter.peak_right) > 0.002
    });

    mixer.pause_bus(&AudioBusId::BGM).unwrap();
    wait_for_device("the BGM callback did not publish silence", || {
        bgm_meter(&mixer) == AudioBusMeter::default()
    });
    let paused_at = playback.position();
    // Finishing playback on a separate bus confirms native callbacks continued during the pause.
    let witness = mixer
        .play_stream(
            &opus(),
            &AudioBusId::SFX,
            AudioStreamSettings {
                volume: 0.08,
                ..Default::default()
            },
        )
        .unwrap();
    wait_for_device("device stopped rendering while BGM was paused", || {
        witness.state() == PlaybackState::Finished
    });
    assert_eq!(playback.position(), paused_at);
    assert_eq!(bgm_meter(&mixer), AudioBusMeter::default());

    mixer.resume_bus(&AudioBusId::BGM).unwrap();
    wait_for_device("device did not resume the stream", || {
        playback.position() != paused_at
    });
    playback.stop(Duration::ZERO);
    assert!(playback.take_error().is_none());
}

#[cfg(feature = "device")]
fn wait_for_device(description: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ready() {
        assert!(Instant::now() < deadline, "{description}");
        std::thread::park_timeout(millis(1));
    }
}

#[test]
fn vorbis_stream_plays_from_a_tail_position_and_finishes() {
    let stream =
        AudioStream::from_bytes(hex_bytes(include_str!("../fixtures/tone.ogg.hex"))).unwrap();
    assert_eq!(stream.format(), AudioStreamFormat::Vorbis);
    assert_eq!(stream.duration(), millis(160));
    assert_eq!(stream.sample_rate(), 8_000);

    let mut mixer = AudioMixer::mock().unwrap();
    let mut playback = mixer
        .play_stream(
            &stream,
            &AudioBusId::BGM,
            AudioStreamSettings {
                start_position: millis(144),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(playback.position(), millis(144));
    mixer.advance_mock(millis(2));
    assert_eq!(playback.position(), millis(146));
    assert!(bgm_meter(&mixer).peak_left > 0.01);
    mixer.advance_mock(millis(18));
    assert_eq!(playback.state(), PlaybackState::Finished);
    assert_eq!(playback.position(), stream.duration());
    assert!(playback.take_error().is_none());
}

#[test]
fn whole_stream_loop_wraps_from_the_last_source_frame_to_the_beginning() {
    let stream =
        AudioStream::from_bytes(hex_bytes(include_str!("../fixtures/tone.ogg.hex"))).unwrap();
    let mut mixer = AudioMixer::mock().unwrap();
    let mut playback = mixer
        .play_stream(
            &stream,
            &AudioBusId::BGM,
            looping(144, 144, 146).with_full_loop(),
        )
        .unwrap();
    mixer.advance_mock(millis(20));
    assert_eq!(playback.state(), PlaybackState::Playing);
    assert_eq!(playback.position(), millis(4));
    assert!(playback.take_error().is_none());
}

#[test]
fn cooked_opus_plays_an_intro_once_then_loops_and_obeys_bus_pause() {
    let cooked = nara_audio::cook_audio(&opus_bytes()).unwrap();
    let stream = AudioStream::from_cooked(cooked).unwrap();
    assert_eq!(stream.format(), AudioStreamFormat::Opus);
    assert_eq!(stream.sample_rate(), 48_000);
    assert_eq!(stream.duration(), millis(160));

    let mut mixer = AudioMixer::mock().unwrap();
    let mut playback = mixer
        .play_stream(&stream, &AudioBusId::BGM, looping(4, 65, 120))
        .unwrap();
    assert_eq!(playback.position(), millis(4));
    advance_until(&mut mixer, |_| playback.position() >= millis(20));
    let intro = bgm_meter(&mixer);
    assert!(
        intro.peak_left > 0.17 && intro.peak_right < 0.1,
        "{intro:?}"
    );

    advance_until(&mut mixer, |_| playback.position() >= millis(111));
    let music = bgm_meter(&mixer);
    assert!(
        music.peak_right > 0.17 && music.peak_left < 0.1,
        "{music:?}"
    );
    advance_until(&mut mixer, |_| playback.position() < millis(111));
    assert!((millis(65)..millis(70)).contains(&playback.position()));

    mixer.pause_bus(&AudioBusId::BGM).unwrap();
    let cursor = playback.position();
    mixer.advance_mock(millis(350));
    assert_eq!(playback.state(), PlaybackState::Paused);
    assert_eq!(playback.position(), cursor);
    assert_eq!(bgm_meter(&mixer), AudioBusMeter::default());
    mixer.resume_bus(&AudioBusId::BGM).unwrap();
    advance_until(&mut mixer, |_| playback.position() > cursor);

    mixer.pause_all();
    playback.stop(Duration::ZERO);
    mixer.advance_mock(millis(1));
    assert_eq!(playback.state(), PlaybackState::Stopped);
    assert!(playback.take_error().is_none());
}

#[test]
fn bgm_crossfade_overlaps_streams_and_holds_while_the_mixer_is_paused() {
    let stream = opus();
    let mut mixer = AudioMixer::mock().unwrap();
    mixer
        .crossfade_bgm(&stream, looping(4, 5, 28), Duration::ZERO)
        .unwrap();
    advance_until(&mut mixer, |mixer| bgm_meter(mixer).peak_left > 0.17);
    let cursor = mixer.bgm_playback().unwrap().position();
    assert!(matches!(
        mixer.crossfade_bgm(&stream, looping(60, 70, 70), millis(40)),
        Err(AudioError::Stream(AudioStreamError::InvalidLoop)),
    ));
    assert_eq!(mixer.bgm_playback().unwrap().position(), cursor);

    mixer.pause_all();
    mixer
        .crossfade_bgm(&stream, looping(60, 60, 145), millis(40))
        .unwrap();
    mixer.advance_mock(millis(200));
    assert_eq!(bgm_meter(&mixer), AudioBusMeter::default());
    assert_eq!(mixer.bgm_playback().unwrap().position(), millis(60));

    mixer.resume_all();
    advance_until(&mut mixer, |mixer| {
        mixer.bgm_playback().unwrap().position() >= millis(80)
    });
    let overlap = bgm_meter(&mixer);
    assert!(
        overlap.peak_left > 0.08 && overlap.peak_right > 0.08,
        "{overlap:?}"
    );
    advance_until(&mut mixer, |mixer| {
        mixer.bgm_playback().unwrap().position() >= millis(115)
    });
    let after = bgm_meter(&mixer);
    assert!(
        after.peak_right > 0.17 && after.peak_left < 0.08,
        "{after:?}"
    );
}

#[test]
fn mock_stream_seeks_and_combines_pause_gates() {
    let stream = opus();
    let mut mixer = AudioMixer::mock().unwrap();
    let settings = AudioStreamSettings {
        volume: 0.75,
        start_position: millis(4),
        ..Default::default()
    };
    assert!(matches!(
        mixer.play_stream_with_options(
            &stream,
            &AudioBusId::BGM,
            settings.clone(),
            AudioStreamOptions {
                pitch: f32::INFINITY,
                paused: true
            },
        ),
        Err(AudioError::InvalidPitch)
    ));
    let mut playback = mixer
        .play_stream_with_options(
            &stream,
            &AudioBusId::BGM,
            settings,
            AudioStreamOptions {
                pitch: 2.0,
                paused: true,
            },
        )
        .unwrap();
    assert_eq!(playback.volume(), 0.75);
    assert_eq!(playback.pitch(), 2.0);
    assert!(playback.is_paused());
    mixer.advance_mock(millis(40));
    assert_eq!(playback.position(), millis(4));
    assert_eq!(bgm_meter(&mixer), AudioBusMeter::default());

    assert!(matches!(
        playback.seek(Duration::MAX),
        Err(AudioStreamError::InvalidSeek)
    ));
    mixer.pause_bus(&AudioBusId::BGM).unwrap();
    playback.seek(millis(60)).unwrap();
    playback.seek(millis(94)).unwrap();
    mixer.advance_mock(millis(10));
    assert_eq!(playback.position(), millis(94));
    playback.resume();
    mixer.advance_mock(millis(30));
    assert!(!playback.is_paused());
    assert_eq!(playback.state(), PlaybackState::Paused);
    assert_eq!(playback.position(), millis(94));

    mixer.resume_bus(&AudioBusId::BGM).unwrap();
    advance_until(&mut mixer, |mixer| {
        playback.position() >= millis(105) && bgm_meter(mixer).peak_right > 0.1
    });
    playback.seek(millis(4)).unwrap();
    mixer.advance_mock(millis(1));
    assert!(bgm_meter(&mixer).peak_right < 0.1);
    advance_until(&mut mixer, |mixer| bgm_meter(mixer).peak_left > 0.1);
    assert!(playback.position() < millis(35));

    playback.pause();
    let cursor = playback.position();
    mixer.advance_mock(millis(50));
    assert!(playback.is_paused());
    assert_eq!(playback.position(), cursor);
    assert_eq!(bgm_meter(&mixer), AudioBusMeter::default());
    assert!(playback.take_error().is_none());
}

#[test]
fn mock_stream_wraps_large_seeks_and_uses_the_audio_clock_for_tweens() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mut playback = mixer
        .play_stream(&opus(), &AudioBusId::BGM, looping(60, 60, 145))
        .unwrap();
    playback.pause();
    playback.seek(Duration::MAX).unwrap();
    mixer.advance_mock(millis(1));
    assert!((millis(60)..millis(145)).contains(&playback.position()));
    playback.seek(millis(155)).unwrap();
    mixer.advance_mock(millis(1));
    assert_eq!(playback.position(), millis(70));
    playback.resume();
    advance_until(&mut mixer, |mixer| bgm_meter(mixer).peak_right > 0.17);
    let baseline = bgm_meter(&mixer).peak_right;

    assert!(matches!(
        playback.set_volume(f32::NAN, millis(20)),
        Err(AudioError::InvalidVolume)
    ));
    assert!(matches!(
        playback.set_pitch(0.0, millis(20)),
        Err(AudioError::InvalidPitch)
    ));
    assert_eq!(playback.volume(), 1.0);
    assert_eq!(playback.pitch(), 1.0);
    playback.set_volume(0.25, millis(20)).unwrap();
    playback.set_pitch(2.0, millis(20)).unwrap();
    assert_eq!(playback.volume(), 0.25);
    assert_eq!(playback.pitch(), 2.0);
    let start = playback.position();
    mixer.pause_all();
    mixer.advance_mock(millis(50));
    assert_eq!(playback.position(), start);
    assert_eq!(bgm_meter(&mixer), AudioBusMeter::default());

    mixer.resume_all();
    mixer.advance_mock(millis(10));
    assert!(playback.position().abs_diff(start + millis(12)) < millis(2));
    assert!((0.35..0.65).contains(&(bgm_meter(&mixer).peak_right / baseline)));
    mixer.advance_mock(millis(10));
    assert!(playback.position().abs_diff(start + millis(30)) < millis(2));
    assert!((0.17..0.36).contains(&(bgm_meter(&mixer).peak_right / baseline)));
    playback.set_volume(0.0, Duration::ZERO).unwrap();
    mixer.advance_mock(millis(1));
    assert_eq!(bgm_meter(&mixer), AudioBusMeter::default());
}

#[test]
fn ecs_stream_applies_manual_play_live_controls_and_releases_removed_voices() {
    let mut app = App::new();
    app.add_plugins(AudioPlugin::mock()).unwrap();
    let player = AudioStreamPlayer::from_stream(opus())
        .with_bus(AudioBusId::BGM)
        .with_autoplay(false)
        .with_paused(true)
        .with_volume(1.0)
        .with_pitch(1.0);
    let entity = app.world_mut().unwrap().spawn(player).id();
    let state = |app: &App| {
        app.world()
            .get::<AudioStreamPlayback>(entity)
            .unwrap()
            .state()
    };
    let position = |app: &App| {
        app.world()
            .get::<AudioStreamPlayback>(entity)
            .unwrap()
            .position()
    };
    let meter = |app: &App| bgm_meter(app.world().resource::<AudioMixer>());

    app.step_fixed(millis(1)).unwrap();
    assert_eq!(state(&app), PlaybackState::Idle);
    app.world_mut()
        .unwrap()
        .get_mut::<AudioStreamPlayback>(entity)
        .unwrap()
        .play();
    app.step_fixed(millis(1)).unwrap();
    assert_eq!(state(&app), PlaybackState::Paused);
    assert_eq!(position(&app), Some(Duration::ZERO));
    app.world_mut()
        .unwrap()
        .get_mut::<AudioStreamPlayer>(entity)
        .unwrap()
        .paused = false;
    step_until(&mut app, |app| meter(app).peak_left > 0.17);

    let cursor = position(&app);
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);
    app.update_with_delta(millis(50)).unwrap();
    assert_eq!(state(&app), PlaybackState::Paused);
    assert_eq!(position(&app), cursor);
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(false);

    {
        let mut controls = app
            .world_mut()
            .unwrap()
            .get_mut::<AudioStreamPlayer>(entity)
            .unwrap();
        controls.looping = true;
        controls.pitch = 2.0;
        controls.volume = 0.0;
    }
    step_until(&mut app, |app| {
        position(app).is_some_and(|position| position >= millis(130))
    });
    assert_eq!(meter(&app), AudioBusMeter::default());
    step_until(&mut app, |app| {
        position(app).is_some_and(|position| position < millis(40))
    });
    assert_eq!(state(&app), PlaybackState::Playing);

    app.world_mut()
        .unwrap()
        .get_mut::<AudioStreamPlayer>(entity)
        .unwrap()
        .volume = 1.0;
    step_until(&mut app, |app| {
        meter(app).peak_left.max(meter(app).peak_right) > 0.1
    });
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<AudioStreamPlayer>();
    assert_eq!(state(&app), PlaybackState::Idle);
    app.step_fixed(millis(1)).unwrap();
    assert_eq!(meter(&app), AudioBusMeter::default());

    let music = AudioStreamPlayer::music(opus());
    assert!(music.looping);
    assert_eq!(music.bus, AudioBusId::BGM);
    app.world_mut().unwrap().entity_mut(entity).insert(music);
    step_until(&mut app, |app| meter(app).peak_left > 0.17);
    app.world_mut().unwrap().despawn(entity);
    app.step_fixed(millis(1)).unwrap();
    assert_eq!(meter(&app), AudioBusMeter::default());
}

#[test]
fn ecs_stream_reports_typed_errors_and_retries_on_manual_play() {
    let mut app = App::new();
    app.add_plugins(AudioPlugin::mock()).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(AudioStreamPlayer::from_stream(opus()).with_bus(AudioBusId::new("missing")))
        .id();
    app.step_fixed(millis(1)).unwrap();
    let playback = app.world().get::<AudioStreamPlayback>(entity).unwrap();
    assert_eq!(playback.state(), PlaybackState::Failed);
    assert!(
        matches!(playback.error(), Some(AudioError::UnknownBus(bus)) if bus.as_str() == "missing")
    );

    let world = app.world_mut().unwrap();
    world.get_mut::<AudioStreamPlayer>(entity).unwrap().bus = AudioBusId::BGM;
    world.get_mut::<AudioStreamPlayback>(entity).unwrap().play();
    app.step_fixed(millis(1)).unwrap();
    let playback = app.world().get::<AudioStreamPlayback>(entity).unwrap();
    assert_eq!(playback.state(), PlaybackState::Playing);
    assert!(playback.error().is_none());

    app.world_mut()
        .unwrap()
        .get_mut::<AudioStreamPlayer>(entity)
        .unwrap()
        .pitch = f32::NAN;
    app.step_fixed(millis(1)).unwrap();
    let playback = app.world().get::<AudioStreamPlayback>(entity).unwrap();
    assert_eq!(playback.state(), PlaybackState::Failed);
    assert!(matches!(playback.error(), Some(AudioError::InvalidPitch)));
}

#[test]
fn entity_cloning_reuses_the_stream_and_creates_an_independent_voice() {
    use nara_ecs::bevy_ecs::entity::EntityCloner;

    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let original = app
        .world_mut()
        .unwrap()
        .spawn(AudioStreamPlayer::from_stream(opus()).with_paused(true))
        .id();
    app.step_fixed(millis(1)).unwrap();
    let world = app.world_mut().unwrap();
    let clone = EntityCloner::build_opt_out(world)
        .finish()
        .spawn_clone(world, original);
    let copied = world.get::<AudioStreamPlayback>(clone).unwrap();
    assert_eq!(copied.state(), PlaybackState::Idle);
    assert_eq!(copied.position(), None);
    world
        .get_mut::<AudioStreamPlayback>(original)
        .unwrap()
        .stop();
    app.step_fixed(millis(1)).unwrap();
    let world = app.world();
    assert_eq!(
        world.get::<AudioStreamPlayback>(original).unwrap().state(),
        PlaybackState::Stopped
    );
    let copied = world.get::<AudioStreamPlayback>(clone).unwrap();
    assert_eq!(copied.state(), PlaybackState::Paused);
    assert_eq!(copied.position(), Some(Duration::ZERO));
}

#[cfg(feature = "cooked")]
#[test]
fn standalone_audio_plugin_requests_nonresident_cooked_audio() {
    use nara_asset::{
        AssetAppExt, AssetLoadError, AssetPlugin, AssetProductRef, NpakEntryKind,
        RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetRequest, RuntimeAssetSource,
        SegmentCancellation,
    };
    use nara_core::AssetId;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    struct DelayedAudio {
        id: AssetId,
        cooked: Vec<u8>,
        requested: Arc<AtomicBool>,
        request_completed: mpsc::Sender<()>,
    }

    impl RuntimeAssetBackend for DelayedAudio {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            id: AssetId,
            kind: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            assert_eq!(id, self.id);
            assert_eq!(kind, Some(NpakEntryKind::Audio));
            if self.requested.load(Ordering::Acquire) {
                Ok(self.cooked.clone())
            } else {
                Err(AssetLoadError::NotResident {
                    reference: AssetProductRef::primary(id),
                })
            }
        }

        fn request<'a>(
            &'a self,
            reference: AssetProductRef,
            cancel: &'a SegmentCancellation,
        ) -> RuntimeAssetRequest<'a> {
            Box::pin(async move {
                assert_eq!(reference, AssetProductRef::primary(self.id));
                assert!(!cancel.is_cancelled());
                self.requested.store(true, Ordering::Release);
                self.request_completed.send(()).unwrap();
                Ok(())
            })
        }
    }

    let id = "bb981dea-4da9-4d81-8d02-0c70f3ea9a59".parse().unwrap();
    let requested = Arc::new(AtomicBool::new(false));
    let (request_completed, completed) = mpsc::channel();
    let cooked =
        nara_audio::cook_audio(&hex_bytes(include_str!("../fixtures/tone.ogg.hex"))).unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AudioPlugin::mock()))
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(DelayedAudio {
            id,
            cooked,
            requested: requested.clone(),
            request_completed,
        }))
        .unwrap();
    let original = app
        .world_mut()
        .unwrap()
        .spawn(AudioStreamPlayer {
            paused: true,
            ..AudioStreamPlayer::new(id)
        })
        .id();
    let deadline = Instant::now() + Duration::from_secs(2);
    app.step_fixed(millis(1)).unwrap();
    completed
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .expect("the asset backend did not complete the request");
    loop {
        let playback = app.world().get::<AudioStreamPlayback>(original).unwrap();
        assert!(playback.error().is_none(), "{:?}", playback.error());
        if playback.state() == PlaybackState::Paused {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "cooked audio request did not complete"
        );
        app.step_fixed(millis(1)).unwrap();
        std::thread::yield_now();
    }
    assert!(requested.load(Ordering::Acquire));
}

fn step_until(app: &mut App, ready: impl Fn(&App) -> bool) {
    for _ in 0..2_000 {
        if ready(app) {
            return;
        }
        app.step_fixed(millis(1)).unwrap();
    }
    assert!(
        ready(app),
        "stream player did not reach the requested state"
    );
}

pub(super) fn opus() -> AudioStream {
    AudioStream::from_bytes(opus_bytes()).unwrap()
}

fn opus_bytes() -> Vec<u8> {
    // FFmpeg/libopus encoded 160 ms of stereo audio. The tone moves from left to right at 35 ms.
    hex_bytes(include_str!("../fixtures/stereo.opus.hex"))
}

fn looping(start: u64, from: u64, to: u64) -> AudioStreamSettings {
    AudioStreamSettings {
        start_position: millis(start),
        loop_region: Some(millis(from)..millis(to)),
        ..Default::default()
    }
}

fn advance_until(mixer: &mut AudioMixer, ready: impl Fn(&AudioMixer) -> bool) {
    for _ in 0..2_000 {
        if ready(mixer) {
            return;
        }
        mixer.advance_mock(millis(1));
    }
    assert!(
        ready(mixer),
        "stream did not reach the requested playback state"
    );
}

fn bgm_meter(mixer: &AudioMixer) -> AudioBusMeter {
    mixer.meter_snapshot()[&AudioBusId::BGM]
}

fn millis(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn hex_bytes(text: &str) -> Vec<u8> {
    text.split_whitespace()
        .flat_map(|line| {
            (0..line.len())
                .step_by(2)
                .map(|index| &line[index..index + 2])
        })
        .map(|pair| u8::from_str_radix(pair, 16).unwrap())
        .collect()
}

#[test]
fn file_player_defers_probe_and_reports_missing_file_without_starting_a_voice() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let e = app
        .world_mut()
        .unwrap()
        .spawn(AudioStreamPlayer::from_file(
            "tests/fixtures/missing-track.ogg",
        ))
        .id();
    let playback = |app: &App| app.world().get::<AudioStreamPlayback>(e).unwrap().state();
    app.step_fixed(millis(1)).unwrap();
    assert_eq!(playback(&app), PlaybackState::WaitingForClip);
    step_until(&mut app, |a| playback(a) == PlaybackState::Failed);
    assert!(
        app.world()
            .get::<AudioStreamPlayback>(e)
            .unwrap()
            .error()
            .is_some()
    );
}
