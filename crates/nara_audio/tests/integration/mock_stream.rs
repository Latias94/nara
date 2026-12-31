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
    let epoch = mixer.causal_snapshot().audio_epoch.unwrap();
    let replacement = mixer.rebuild_output().unwrap();
    assert_eq!(replacement.output(), AudioOutput::Device);
    assert!(replacement.causal_snapshot().audio_epoch.unwrap() > epoch);
    wait_for_device("replacement renderer did not start", || {
        replacement.master_meter().rendered_frame > 0
    });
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
    assert_eq!(playback.state(), PlaybackState::Playing);
    assert!(matches!(
        playback.control_error(),
        Some(AudioError::InvalidPitch)
    ));
    assert!(playback.error().is_none());
    let phase = playback.position().unwrap();
    app.step_fixed(millis(5)).unwrap();
    assert!(
        app.world()
            .get::<AudioStreamPlayback>(entity)
            .unwrap()
            .position()
            .unwrap()
            > phase
    );
    let world = app.world_mut().unwrap();
    world.get_mut::<AudioStreamPlayer>(entity).unwrap().pitch = 1.;
    let invalid = world
        .spawn(AudioStreamPlayer::from_stream(opus()).with_pitch(f32::NAN))
        .id();
    app.step_fixed(millis(1)).unwrap();
    assert!(
        app.world()
            .get::<AudioStreamPlayback>(entity)
            .unwrap()
            .control_error()
            .is_none()
    );
    let playback = app.world().get::<AudioStreamPlayback>(invalid).unwrap();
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

#[cfg(feature = "cooked")]
#[test]
fn npak_audio_stream_performs_zero_whole_entry_reads_and_matches_pcm_across_reopens_and_seeks() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use nara_asset::{
        AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetBackend, RuntimeAssetMode,
        RuntimeAssetPayload, RuntimeAssetSource,
        cooked::{NpakArchive, NpakCompression, NpakInput, write_npak},
    };
    use nara_core::AssetId;

    struct CountingAudioBackend {
        archive: Arc<NpakArchive>,
        whole_reads: Arc<AtomicUsize>,
        slice_opens: Arc<AtomicUsize>,
        fail_slice_io: Arc<AtomicBool>,
    }

    impl RuntimeAssetBackend for CountingAudioBackend {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn has_product_kind_index(&self) -> bool {
            true
        }

        fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
            self.product_kind(AssetProductRef::primary(id))
        }

        fn product_kind(
            &self,
            reference: AssetProductRef,
        ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
            Ok(self.archive.entry_product(reference).map(|e| e.kind))
        }

        fn read_asset(
            &self,
            id: AssetId,
            expected: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            self.read_product(AssetProductRef::primary(id), expected)
                .map(|p| p.bytes)
        }

        fn read_product(
            &self,
            reference: AssetProductRef,
            expected: Option<NpakEntryKind>,
        ) -> Result<RuntimeAssetPayload, AssetLoadError> {
            self.whole_reads.fetch_add(1, Ordering::AcqRel);
            let bytes = match expected {
                Some(kind) => self.archive.read_product_kind(reference, kind),
                None => self.archive.read_product(reference),
            }
            .map_err(|error| match error {
                nara_asset::cooked::NpakError::NotFound(reference) => {
                    AssetLoadError::NotFound { reference }
                }
                error => error.into(),
            })?;
            Ok(RuntimeAssetPayload::new(bytes, RuntimeAssetMode::Cooked))
        }

        fn open_product_slice(
            &self,
            product: AssetProductRef,
        ) -> std::io::Result<Option<Arc<dyn nara_core::ReopenableBytes>>> {
            if self.fail_slice_io.load(Ordering::Acquire) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected slice I/O failure",
                ));
            }
            self.slice_opens.fetch_add(1, Ordering::AcqRel);
            self.archive.open_product_slice(product)
        }

        fn product_uncompressed_len(
            &self,
            product: AssetProductRef,
        ) -> std::io::Result<Option<u64>> {
            match self.archive.product_byte_len(product) {
                Some((len, NpakCompression::None)) => Ok(Some(len)),
                Some(_) => Ok(None),
                None => Err(std::io::ErrorKind::NotFound.into()),
            }
        }
    }

    let vorbis_raw = hex_bytes(include_str!("../fixtures/tone.ogg.hex"));
    let vorbis_cooked = nara_audio::cook_audio(&vorbis_raw).unwrap();
    let opus_cooked = nara_audio::cook_audio(&opus_bytes()).unwrap();

    let vorbis_id: AssetId = "0193f400-1111-7000-8000-000000000001".parse().unwrap();
    let opus_id: AssetId = "0193f400-1111-7000-8000-000000000002".parse().unwrap();
    let compressed_id: AssetId = "0193f400-1111-7000-8000-000000000003".parse().unwrap();

    let dir = std::env::temp_dir().join(format!(
        "nara-audio-stream-npak-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let npak_path = dir.join("audio.npak");
    let mut file = std::fs::File::create(&npak_path).unwrap();
    // Create a compressible NAUD payload by appending zero-padding is invalid Ogg; instead test
    // compressed fallback with a valid LZ4-compressible Vorbis or Opus (long-tone compresses well).
    let long_vorbis = hex_bytes(include_str!("../fixtures/long-tone.ogg.hex"));
    let long_vorbis_cooked = nara_audio::cook_audio(&long_vorbis).unwrap();
    write_npak(
        &mut file,
        &[
            NpakInput::new(
                vorbis_id,
                NpakEntryKind::Audio,
                &vorbis_cooked,
                NpakCompression::None,
            ),
            NpakInput::new(
                opus_id,
                NpakEntryKind::Audio,
                &opus_cooked,
                NpakCompression::None,
            ),
            NpakInput::new(
                compressed_id,
                NpakEntryKind::Audio,
                &long_vorbis_cooked,
                NpakCompression::Lz4,
            ),
        ],
    )
    .unwrap();
    drop(file);

    let archive = Arc::new(NpakArchive::open(&npak_path).unwrap());
    let whole_reads = Arc::new(AtomicUsize::new(0));
    let slice_opens = Arc::new(AtomicUsize::new(0));
    let fail_slice_io = Arc::new(AtomicBool::new(false));
    let source = RuntimeAssetSource::new(CountingAudioBackend {
        archive: Arc::clone(&archive),
        whole_reads: Arc::clone(&whole_reads),
        slice_opens: Arc::clone(&slice_opens),
        fail_slice_io: Arc::clone(&fail_slice_io),
    });

    // Open both Vorbis and Opus directly from file-backed NPAK with ZERO whole-entry reads!
    let sliced_vorbis =
        AudioStream::from_asset_source(&source, AssetProductRef::primary(vorbis_id)).unwrap();
    let sliced_opus =
        AudioStream::from_asset_source(&source, AssetProductRef::primary(opus_id)).unwrap();
    assert_eq!(whole_reads.load(Ordering::Acquire), 0);
    assert_eq!(slice_opens.load(Ordering::Acquire), 2);

    let cooked_vorbis = AudioStream::from_cooked(vorbis_cooked).unwrap();
    let cooked_opus = AudioStream::from_cooked(opus_cooked).unwrap();
    assert_eq!(sliced_vorbis.format(), cooked_vorbis.format());
    assert_eq!(sliced_vorbis.sample_rate(), cooked_vorbis.sample_rate());
    assert_eq!(sliced_vorbis.duration(), cooked_vorbis.duration());
    assert_eq!(sliced_opus.format(), cooked_opus.format());
    assert_eq!(sliced_opus.sample_rate(), cooked_opus.sample_rate());
    assert_eq!(sliced_opus.duration(), cooked_opus.duration());

    // Compare rendered playback (including reopening twice, looping, and seeking!) bit-identically.
    let render_trace = |stream: &AudioStream| {
        let mut mixer = AudioMixer::mock().unwrap();
        let mut p1 = mixer
            .play_stream(stream, &AudioBusId::BGM, looping(4, 65, 120))
            .unwrap();
        // Reopen a second simultaneous playback on SFX from the same AudioStream!
        let mut p2 = mixer
            .play_stream(
                stream,
                &AudioBusId::SFX,
                looping(0, 0, 145).with_full_loop(),
            )
            .unwrap();
        let mut trace = Vec::new();
        for step in 0..40 {
            mixer.advance_mock(millis(5));
            if step == 15 {
                p1.seek(millis(90)).unwrap();
                p2.seek(millis(130)).unwrap();
            }
            let meters = mixer.meter_snapshot();
            trace.push((
                p1.position(),
                p2.position(),
                meters[&AudioBusId::BGM].peak_left.to_bits(),
                meters[&AudioBusId::BGM].peak_right.to_bits(),
                meters[&AudioBusId::SFX].peak_left.to_bits(),
                meters[&AudioBusId::SFX].peak_right.to_bits(),
            ));
        }
        trace
    };
    assert_eq!(render_trace(&sliced_opus), render_trace(&cooked_opus));
    assert_eq!(whole_reads.load(Ordering::Acquire), 0);

    // Real I/O errors during open_product_slice MUST NOT be swallowed into fallback reads!
    fail_slice_io.store(true, Ordering::Release);
    let err =
        AudioStream::from_asset_source(&source, AssetProductRef::primary(vorbis_id)).unwrap_err();
    assert!(
        matches!(err, AudioStreamError::Io(io_err) if io_err.kind() == std::io::ErrorKind::BrokenPipe)
    );
    assert_eq!(whole_reads.load(Ordering::Acquire), 0);
    fail_slice_io.store(false, Ordering::Release);

    // Outer-compressed LZ4 NPAK entry cleanly falls back to full read once.
    if archive
        .product_byte_len(AssetProductRef::primary(compressed_id))
        .is_some_and(|(_, c)| c != NpakCompression::None)
    {
        let fallback =
            AudioStream::from_asset_source(&source, AssetProductRef::primary(compressed_id))
                .unwrap();
        assert_eq!(fallback.format(), AudioStreamFormat::Vorbis);
        assert_eq!(whole_reads.load(Ordering::Acquire), 1);
    }

    drop(sliced_vorbis);
    drop(sliced_opus);
    drop(source);
    drop(archive);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "cooked")]
#[test]
fn audio_stream_player_cold_loads_via_segmented_slice_and_releases_backing_on_finish() {
    use std::sync::{Arc, Mutex};

    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, NpakEntryKind, RuntimeAssetSource,
        SegmentBudgetConfig, SegmentError, SegmentGet, SegmentHttpResponse, SegmentMemory,
        SegmentSink, SegmentTransport, SegmentedAssetBackend,
        cooked::{
            AssetBuildManifest, AssetSegmentDescriptor, AssetSegmentProduct, NpakCompression,
            NpakInput, SegmentId, encode_npak,
        },
    };
    use nara_core::AssetId;

    type SegmentStore = Arc<Mutex<Vec<(SegmentId, Vec<u8>)>>>;

    #[derive(Clone, Default)]
    struct AutoTransport(SegmentStore);

    impl SegmentTransport for AutoTransport {
        fn get(
            &self,
            request: SegmentGet,
            sink: SegmentSink,
        ) -> Result<Box<dyn Send + Sync>, SegmentError> {
            let bytes = self
                .0
                .lock()
                .unwrap()
                .iter()
                .find(|(id, _)| *id == request.segment)
                .map(|(_, b)| b.clone())
                .ok_or(SegmentError::UnknownSegment(request.segment))?;
            sink.response(SegmentHttpResponse::Full)?;
            sink.push(&bytes)?;
            sink.complete(Ok(()));
            Ok(Box::new(()))
        }
    }

    let boot_id: AssetId = "0193f400-2222-7000-8000-000000000001".parse().unwrap();
    let audio_id: AssetId = "0193f400-2222-7000-8000-000000000002".parse().unwrap();
    let cooked_vorbis =
        nara_audio::cook_audio(&hex_bytes(include_str!("../fixtures/tone.ogg.hex"))).unwrap();
    let boot_pack = encode_npak(&[NpakInput::new(
        boot_id,
        NpakEntryKind::Raw,
        b"boot",
        NpakCompression::None,
    )])
    .unwrap();
    let audio_pack = encode_npak(&[NpakInput::new(
        audio_id,
        NpakEntryKind::Audio,
        &cooked_vorbis,
        NpakCompression::None,
    )])
    .unwrap();
    let manifest = AssetBuildManifest::new(
        AssetSegmentDescriptor {
            byte_len: boot_pack.len() as u64,
            digest: blake3::hash(&boot_pack),
            product_count: 1,
            dependencies: Vec::new(),
        },
        vec![AssetSegmentDescriptor {
            byte_len: audio_pack.len() as u64,
            digest: blake3::hash(&audio_pack),
            product_count: 1,
            dependencies: Vec::new(),
        }],
        [
            (
                AssetProductRef::primary(boot_id),
                AssetSegmentProduct {
                    segment: SegmentId::BOOT,
                    kind: NpakEntryKind::Raw,
                },
            ),
            (
                AssetProductRef::primary(audio_id),
                AssetSegmentProduct {
                    segment: SegmentId(1),
                    kind: NpakEntryKind::Audio,
                },
            ),
        ]
        .into_iter()
        .collect(),
    )
    .unwrap();

    let transport = AutoTransport(Arc::new(Mutex::new(vec![
        (SegmentId::BOOT, boot_pack),
        (SegmentId(1), audio_pack),
    ])));
    let backend =
        SegmentedAssetBackend::new(manifest, transport, SegmentBudgetConfig::wasm_standard());
    let expected_audio_cost =
        SegmentBudgetConfig::resident_product_bytes(cooked_vorbis.len() as u64) as usize;
    // Exercise the director from a completely cold segment, then restore the cold
    // fixture for the ECS stream path below.
    {
        let mut prefetch = nara_audio::MusicPrefetch::default();
        let source = RuntimeAssetSource::new(backend.clone());
        nara_app::tasks::block_on(prefetch.open(&source, AssetProductRef::primary(audio_id)))
            .unwrap();
        let mixer = AudioMixer::mock().unwrap();
        prefetch.prime(&mixer, 0..1280).unwrap();
        assert_eq!(prefetch.state(), nara_audio::MusicPrefetchState::Ready);
        assert_eq!(mixer.voice_totals().streaming, 1);
        assert!(backend.evict_segment(SegmentId(1)));
    }
    assert_eq!(backend.budget_used(SegmentMemory::ResidentOutput), 0);

    let mut app = App::new();
    app.add_plugins((AssetPlugin, AudioPlugin::mock()))
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(backend.clone()))
        .unwrap();

    let entity = app
        .world_mut()
        .unwrap()
        .spawn(AudioStreamPlayer::new(audio_id).with_bus(AudioBusId::BGM))
        .id();

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        app.step_fixed(millis(2)).unwrap();
        let state = app
            .world()
            .get::<AudioStreamPlayback>(entity)
            .unwrap()
            .state();
        if state == PlaybackState::Playing {
            break;
        }
        assert!(Instant::now() < deadline, "stream never entered Playing");
        std::thread::yield_now();
    }

    // Evict segment 1 while the stream is playing: SharedProductBytes must retain its exact
    // budget lease AND playback must continue uninterrupted to Finished!
    assert!(backend.evict_segment(SegmentId(1)));
    assert_eq!(
        backend.budget_used(SegmentMemory::ResidentOutput),
        expected_audio_cost
    );

    step_until(&mut app, |app| {
        app.world()
            .get::<AudioStreamPlayback>(entity)
            .unwrap()
            .state()
            == PlaybackState::Finished
    });
    // Natural end of playback MUST release the heavy stream backing and drop its budget lease!
    assert_eq!(backend.budget_used(SegmentMemory::ResidentOutput), 0);
}

#[test]
fn audio_clip_pcm_memory_ledger_accounts_and_deduplicates_clones() {
    use nara_asset::{AssetPlugin, Assets, MemoryLedgerResource, add_asset};
    use nara_audio::AudioClip;
    use nara_core::{MemoryCeilingProfile, MemoryDomain, MemoryLedger};

    let ledger = MemoryLedger::new(MemoryCeilingProfile::Desktop);
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AudioPlugin::mock())).unwrap();
    app.insert_resource(MemoryLedgerResource::new(ledger.clone()))
        .unwrap();

    let clip_a = AudioClip::from_mono_f32(48_000, &vec![0.25_f32; 1_000]).unwrap();
    let clip_b = AudioClip::from_mono_f32(48_000, &vec![-0.5_f32; 500]).unwrap();
    let bytes_a = clip_a.pcm_byte_len();
    let bytes_b = clip_b.pcm_byte_len();
    assert_eq!(bytes_a, 1_000 * 8);
    assert_eq!(bytes_b, 500 * 8);

    let (h1, h2, h3) = {
        let world = app.world_mut().unwrap();
        let h1 = add_asset(world, clip_a.clone()).unwrap();
        // Clone sharing the exact same Arc<[Frame]> allocation MUST NOT double-count!
        let h2 = add_asset(world, clip_a).unwrap();
        let h3 = add_asset(world, clip_b).unwrap();
        (h1, h2, h3)
    };
    app.update_with_delta(millis(16)).unwrap();
    assert_eq!(
        ledger.domain_used(MemoryDomain::CpuAudioPcm),
        bytes_a + bytes_b
    );

    // Removing one clone leaves the shared allocation accounted once.
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<AudioClip>>()
        .remove(h1);
    app.update_with_delta(millis(16)).unwrap();
    assert_eq!(
        ledger.domain_used(MemoryDomain::CpuAudioPcm),
        bytes_a + bytes_b
    );

    // Removing the remaining handles releases all PCM bytes cleanly.
    {
        let mut clips = app.world_mut().unwrap().resource_mut::<Assets<AudioClip>>();
        clips.remove(h2);
        clips.remove(h3);
    }
    app.update_with_delta(millis(16)).unwrap();
    assert_eq!(ledger.domain_used(MemoryDomain::CpuAudioPcm), 0);
}
