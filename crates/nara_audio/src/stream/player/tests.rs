use super::*;
use crate::stream::{AudioStreamOptions, AudioStreamSettings};
#[cfg(not(target_family = "wasm"))]
use nara_app::tasks::io_pool;

#[cfg(not(target_family = "wasm"))]
#[test]
fn completed_async_probe_is_reissued_for_replacement_epoch_or_generation() {
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    let stream = AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
    let mut player = AudioStreamPlayer::from_stream(stream.clone());
    player.autoplay = false;
    for change in 0..4 {
        let mut mixer = AudioMixer::mock().unwrap();
        let mut playback = AudioStreamPlayback {
            source: Some(stream.source.clone()),
            state: PlaybackState::WaitingForClip,
            ..Default::default()
        };
        // A completed error must not leak into a subsequent output's manual play.
        let mut wrong = stream.info;
        wrong.frames += 1;
        playback.open_async(stream.source.clone(), Some(wrong), &mixer, &player);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !playback.opening.as_ref().unwrap().task.is_finished() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        match change {
            0 => mixer = AudioMixer::mock().unwrap(),
            1 => {
                mixer
                    .render_control()
                    .unwrap()
                    .epoch_counter()
                    .fetch_add(1, Ordering::Release);
            }
            2 => playback.generation += 1,
            _ => {
                mixer = AudioMixer::mock().unwrap();
                playback.stop();
            }
        }
        playback.update(&player, &mut mixer, None);
        assert!(playback.error().is_none());
        assert!(playback.opening.is_none());
        if change == 3 {
            assert_eq!(playback.state(), PlaybackState::Stopped);
            assert_eq!(mixer.voice_totals().streaming, 0);
        } else {
            assert_eq!(playback.state(), PlaybackState::Playing);
            assert_eq!(mixer.voice_totals().streaming, 1);
            mixer.advance_mock(Duration::from_millis(10));
            assert!(playback.position().unwrap() > Duration::ZERO);
        }
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn completed_open_owns_first_packet_before_publication() {
    let stream = AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
    let mut player = AudioStreamPlayer::from_stream(stream.clone());
    let mut mixer = AudioMixer::mock().unwrap();
    let mut playback = AudioStreamPlayback::default();
    playback.open_async(stream.source.clone(), Some(stream.info), &mixer, &player);
    let prepared = playback.opening.take().unwrap().task.finish().unwrap();
    assert!(matches!(
        prepared.input,
        crate::stream::StreamInput::Ready(..)
    ));
    assert_eq!(mixer.voice_totals().streaming, 1);
    player.volume = 0.;
    player.pitch = 2.;
    player.paused = true;
    playback.start(&player, &mut mixer, Ok(prepared));
    assert!(playback.voice.as_ref().unwrap().controls.paused);
    assert_eq!(mixer.voice_decisions().last().unwrap().effective_gain, 0.);
    let mut pcm = [1.; 960];
    assert!(mixer.render_mock_pcm(&mut pcm));
    assert!(pcm.iter().all(|&x| x == 0.));
    assert_eq!(playback.position(), Some(Duration::ZERO));
    playback.voice.as_mut().unwrap().playback.resume();
    assert!(mixer.render_mock_pcm(&mut pcm));
    assert!(pcm.iter().all(|&x| x == 0.));
    assert_eq!(playback.position(), Some(Duration::from_millis(20)));
    assert_eq!(mixer.voice_totals().streaming, 1);
    assert_eq!(
        rejection(&crate::stream::AudioStreamError::SourceChanged.into()),
        crate::VoiceDecisionReason::StreamSourceChanged
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn retired_preopen_cannot_publish_a_stale_error() {
    let mut mixer = AudioMixer::mock().unwrap();
    let empty = RuntimeAssetSource::from_memory(
        nara_asset::RuntimeAssetMode::Source,
        nara_core::vfs::MemoryAssetSource::new(),
    );
    let id = "0193a100-1111-7000-8000-000000000809".parse().unwrap();
    let mut files = nara_core::vfs::MemoryAssetSource::new();
    files
        .insert(
            &nara_asset::source::asset_id_path(id),
            crate::stream::test_ogg::fixture(),
        )
        .unwrap();
    let source = RuntimeAssetSource::from_memory(nara_asset::RuntimeAssetMode::Source, files);
    let mut playback = AudioStreamPlayback::default();
    let request = StreamRequest::new(empty, id, &mixer, &AudioBusId::BGM).unwrap();
    let old = request.epoch;
    playback.asset = Some(StreamAsset {
        key: (id, 1),
        state: StreamAssetState::Loading(request),
    });
    mixer
        .render_control()
        .unwrap()
        .epoch_counter()
        .fetch_add(1, std::sync::atomic::Ordering::Release);
    assert_ne!(old, mixer.audio_epoch());
    let start = std::time::Instant::now();
    while playback
        .resolve_asset(id, Some((&source, 1)), &mut mixer, &AudioBusId::BGM)
        .is_none()
    {
        assert!(playback.error().is_none());
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    assert!(mixer.voice_decisions().is_empty());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn replacing_a_blocked_asset_retries_after_the_only_probe_retires() {
    use nara_asset::{AssetLoadError, NpakEntryKind, RuntimeAssetBackend, RuntimeAssetMode};
    use std::sync::{Mutex, mpsc};

    struct BlockedAsset {
        first: AssetId,
        entered: mpsc::Sender<AssetId>,
        resume: Mutex<mpsc::Receiver<()>>,
    }
    impl RuntimeAssetBackend for BlockedAsset {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Source
        }
        fn read_asset(
            &self,
            id: AssetId,
            _: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            self.entered.send(id).unwrap();
            if id == self.first {
                self.resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
            Ok(crate::stream::test_ogg::fixture())
        }
    }
    let first = "0193a100-1111-7000-8000-000000000801".parse().unwrap();
    let second = "0193a100-1111-7000-8000-000000000802".parse().unwrap();
    let (entered, reads) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let source = RuntimeAssetSource::new(BlockedAsset {
        first,
        entered,
        resume: Mutex::new(resume),
    });
    let assets = Some((&source, 1));
    let mut mixer = AudioMixer::mock().unwrap();
    mixer
        .set_voice_limits(crate::VoiceAdmissionLimits {
            streams: 1,
            ..mixer.voice_limits()
        })
        .unwrap();
    let mut player = AudioStreamPlayer::new(first);
    let mut playback = AudioStreamPlayback::default();
    playback.update(&player, &mut mixer, assets);
    assert_eq!(reads.recv_timeout(Duration::from_secs(5)).unwrap(), first);
    player.clip = Some(second);
    for _ in 0..3 {
        playback.update(&player, &mut mixer, assets);
        assert_eq!(playback.state(), PlaybackState::WaitingForClip);
        assert!(playback.error().is_none());
        assert_eq!(mixer.voice_totals().streaming, 1);
        assert!(mixer.voice_decisions().is_empty());
    }
    assert!(reads.try_recv().is_err());
    release.send(()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while playback.state() != PlaybackState::Playing {
        assert!(std::time::Instant::now() < deadline);
        playback.update(&player, &mut mixer, assets);
        assert!(playback.error().is_none());
        std::thread::yield_now();
    }
    assert_eq!(reads.try_recv().unwrap(), second);
    assert!(reads.try_recv().is_err());
    assert_eq!(mixer.voice_totals().streaming, 1);
    assert_eq!(mixer.voice_decisions().len(), 1);
    mixer.advance_mock(Duration::from_millis(10));
    assert!(playback.position().unwrap() > Duration::ZERO);
}

#[cfg(all(panic = "unwind", not(target_family = "wasm")))]
#[test]
fn reopening_panic_preserves_the_active_voice_and_releases_candidate_leases() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct PanicOnReopen {
        bytes: Arc<[u8]>,
        opens: AtomicUsize,
    }
    impl nara_core::ReopenableBytes for PanicOnReopen {
        fn byte_len(&self) -> u64 {
            self.bytes.len() as u64
        }
        fn open_reader(&self) -> std::io::Result<Box<dyn nara_core::SeekableRead>> {
            assert_eq!(
                self.opens.fetch_add(1, Ordering::Relaxed),
                0,
                "injected reopen panic"
            );
            Ok(Box::new(std::io::Cursor::new(self.bytes.clone())))
        }
    }
    for asynchronous in [false, true] {
        let mut mixer = AudioMixer::mock().unwrap();
        let mut player = AudioStreamPlayer::music(
            AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap(),
        );
        let mut playback = AudioStreamPlayback::default();
        playback.update(&player, &mut mixer, None);
        mixer.advance_mock(Duration::from_millis(10));
        let (generation, before) = playback.clock_sample().unwrap();
        let decisions = mixer.voice_decisions().len();
        let source = Arc::new(PanicOnReopen {
            bytes: crate::stream::test_ogg::fixture().into(),
            opens: AtomicUsize::new(0),
        });
        let candidate = AudioStream::from_reopenable(source.clone()).unwrap();
        player.stream = Some(candidate.clone());
        if asynchronous {
            // Exercise the device's task delivery path with a deterministic mock clock.
            player.autoplay = false;
            playback.update(&player, &mut mixer, None);
            playback.open_async(candidate.source, Some(candidate.info), &mixer, &player);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !playback.opening.as_ref().unwrap().task.is_finished() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
        }
        for _ in 0..3 {
            playback.update(&player, &mut mixer, None);
            assert!(matches!(
                playback.error(),
                Some(AudioError::Stream(crate::AudioStreamError::DecoderPanicked))
            ));
            assert_eq!(playback.state(), PlaybackState::Playing);
            mixer.advance_mock(Duration::from_millis(10));
        }
        let (current, after) = playback.clock_sample().unwrap();
        assert_eq!(generation, current);
        assert!(after > before);
        assert_eq!(source.opens.load(Ordering::Relaxed), 2);
        assert_eq!(mixer.voice_decisions().len(), decisions + 1);
        assert_eq!(
            mixer.voice_decisions().last().unwrap().reason,
            crate::VoiceDecisionReason::StreamWorkerFailed
        );
        assert_eq!(mixer.voice_totals().streaming, 1);
        assert!(!mixer.pump.workers_pending());
        playback.stop();
        playback.update(&player, &mut mixer, None);
        mixer.advance_mock(Duration::from_millis(50));
        assert_eq!(mixer.voice_totals().streaming, 0);
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn blocked_probe_keeps_close_pending_until_io_returns() {
    use nara_app::{App, RuntimeCandidateRetirementState, RuntimeClosePolicy, RuntimeInstance};
    use std::sync::{Mutex, mpsc};
    struct Blocked {
        entered: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }
    impl nara_core::ReopenableBytes for Blocked {
        fn byte_len(&self) -> u64 {
            1
        }
        fn open_reader(&self) -> std::io::Result<Box<dyn nara_core::SeekableRead>> {
            self.entered.send(()).unwrap();
            self.resume
                .lock()
                .expect("probe channel")
                .recv_timeout(Duration::from_secs(30))
                .unwrap();
            Err(std::io::Error::other("cancelled probe"))
        }
    }
    let mut app = App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    let (entered, started) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let source = Arc::new(StreamSource::AssetSlice(Arc::new(Blocked {
        entered,
        resume: Mutex::new(resume),
    })));
    let mut playback = AudioStreamPlayback::default();
    let player = AudioStreamPlayer::from_stream(
        AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap(),
    );
    let mixer = app.world().resource::<AudioMixer>();
    let pump = mixer.pump.clone();
    playback.open_async(source, None, mixer, &player);
    app.world_mut()
        .unwrap()
        .spawn((player, playback, nara_ecs::Disabled));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    app.world_mut()
        .unwrap()
        .insert_resource(AudioMixer::mock().unwrap());
    assert!(pump.task_lease().is_err());
    let runtime =
        RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
            .unwrap();
    let mut retirement = runtime.finish().unwrap_err();
    assert_eq!(
        retirement.drive_retirement(),
        RuntimeCandidateRetirementState::RetirementIncomplete
    );
    release.send(()).unwrap();
    let now = std::time::Instant::now();
    while pump.workers_pending() {
        assert!(now.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    assert_eq!(
        retirement.drive_retirement(),
        RuntimeCandidateRetirementState::Retired
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn preopen_credits_precede_tasks_and_recover_on_cancel() {
    let stream = AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
    let player = AudioStreamPlayer::from_stream(stream.clone());
    let mut mixer = AudioMixer::mock().unwrap();
    let mut pending = AudioStreamPlayback::default();
    let mut other = AudioStreamPlayback::default();
    let open = |p: &mut AudioStreamPlayback, m: &AudioMixer| {
        p.open_async(stream.source.clone(), Some(stream.info), m, &player)
    };
    mixer
        .set_voice_limits(crate::VoiceAdmissionLimits {
            streams: 0,
            ..mixer.voice_limits()
        })
        .unwrap();
    open(&mut pending, &mixer);
    assert!(pending.opening.is_none());
    assert_eq!(mixer.voice_totals().streaming, 0);
    mixer
        .set_voice_limits(crate::VoiceAdmissionLimits {
            streams: 1,
            ..mixer.voice_limits()
        })
        .unwrap();
    open(&mut pending, &mixer);
    assert!(pending.opening.is_some());
    open(&mut other, &mixer);
    assert!(other.opening.is_none());
    assert_eq!(mixer.voice_totals().streaming, 1);
    assert_eq!(mixer.voice_decisions().len(), 2);
    assert!(
        mixer
            .voice_decisions()
            .iter()
            .all(|d| d.reason == crate::VoiceDecisionReason::DecoderLimit)
    );
    pending.cancel_open();
    let started = std::time::Instant::now();
    while mixer.voice_totals().streaming != 0 {
        mixer.pump.reap();
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::yield_now();
    }
    open(&mut other, &mixer);
    let prepared = other.opening.take().unwrap().task.finish();
    other.start(&player, &mut mixer, prepared);
    assert_eq!(other.state(), PlaybackState::Playing);
    assert_eq!(mixer.voice_totals().streaming, 1);
}
#[cfg(not(target_family = "wasm"))]
#[test]
fn invalid_starts_record_exactly_one_rejection_each() {
    let stream = AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
    let mut player = AudioStreamPlayer::from_stream(stream.clone());
    let mut m = AudioMixer::mock().unwrap();
    assert!(
        m.play_stream_with_options(
            &stream,
            &player.bus,
            Default::default(),
            AudioStreamOptions {
                pitch: 0.,
                paused: false
            }
        )
        .is_err()
    );
    assert!(
        m.crossfade_bgm(
            &stream,
            AudioStreamSettings {
                start_position: Duration::MAX,
                ..Default::default()
            },
            Duration::ZERO
        )
        .is_err()
    );
    let mut p = AudioStreamPlayback::default();
    p.open_async(stream.source.clone(), Some(stream.info), &m, &player);
    let prepared = p.opening.take().unwrap().task.finish().unwrap();
    player.pitch = f32::NAN;
    p.start(&player, &mut m, Ok(prepared));
    assert!(matches!(p.error(), Some(AudioError::InvalidPitch)));
    assert_eq!(m.voice_decisions().len(), 3);
    assert!(
        m.voice_decisions()
            .iter()
            .all(|d| d.reason == crate::VoiceDecisionReason::InvalidStreamSettings)
    );
}
#[test]
fn critical_pressure_defers_music_replacement_without_stalling_the_active_clock() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mut player = AudioStreamPlayer::music(
        AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap(),
    );
    let mut playback = AudioStreamPlayback::default();
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    let (generation, before) = playback.clock_sample().unwrap();
    mixer
        .pump
        .pressure
        .set(nara_core::MemoryPressureLevel::Critical);
    player.stream = Some(AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap());
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    let (current, now) = playback.clock_sample().unwrap();
    assert_eq!(current, generation);
    assert!(now > before);
    mixer
        .pump
        .pressure
        .set(nara_core::MemoryPressureLevel::Nominal);
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    assert!(playback.clock_sample().unwrap().0 > generation);
}
#[test]
fn corrupt_music_candidate_leaves_previous_generation_running() {
    let stream = AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
    let mut player = AudioStreamPlayer::music(stream.clone());
    let mut mixer = AudioMixer::mock().unwrap();
    let mut playback = AudioStreamPlayback::default();
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    let (g, before) = playback.clock_sample().unwrap();
    player.stream = Some(AudioStream {
        source: Arc::new(StreamSource::Bytes(crate::stream::source::EncodedBytes {
            bytes: Arc::from([0; 8]),
            offset: 0,
        })),
        info: stream.info,
    });
    playback.update(&player, &mut mixer, None);
    assert!(playback.error().is_some());
    assert_eq!(playback.state(), PlaybackState::Playing);
    mixer.advance_mock(Duration::from_millis(10));
    playback.update(&player, &mut mixer, None);
    let (generation, now) = playback.clock_sample().unwrap();
    assert_eq!(generation, g);
    assert!(now > before);
    player.paused = true;
    player.volume = 0.;
    let candidate = playback.error().unwrap().to_string();
    player.pitch = f32::NAN;
    player.looping = false;
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    assert_eq!(playback.state(), PlaybackState::Paused);
    let active = &playback.voice.as_ref().unwrap().controls;
    assert_eq!(active.pitch, 1.);
    assert_eq!(active.volume, 0.);
    assert!(!active.looping);
    assert!(playback.control_error().is_some());
    assert_eq!(playback.error().unwrap().to_string(), candidate);
    player.pitch = 1.25;
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    assert_eq!(playback.state(), PlaybackState::Paused);
    assert!(playback.voice.as_ref().unwrap().controls == Controls::from(&player));
    assert!(playback.control_error().is_none());
    assert!(playback.error().is_some());
    player.stream = None;
    playback.update(&player, &mut mixer, None);
    assert_eq!(playback.state(), PlaybackState::Idle);
    assert!(playback.position().is_none());
    player.stream = Some(stream);
    player.paused = false;
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(5));
    assert!(playback.clock_sample().unwrap().0 > g);
    assert!(playback.error().is_none());
    playback.stop();
    playback.update(&player, &mut mixer, None);
    assert_eq!(playback.state(), PlaybackState::Stopped);
    assert!(playback.voice.is_none());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn custom_disabled_undelivered_open_is_cancelled_by_output_close() {
    #[derive(Component)]
    struct Hidden;
    let mut app = nara_app::App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    app.world_mut()
        .unwrap()
        .register_disabling_component::<Hidden>();
    let stream = AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
    let player = AudioStreamPlayer::music(stream.clone());
    let mixer = app.world().resource::<AudioMixer>();
    let pump = mixer.pump.clone();
    let mut playback = AudioStreamPlayback::default();
    let lease = mixer.reserve_stream_decoder(&player.bus).unwrap();
    let controls = Controls::from(&player);
    let worker_pump = pump.clone();
    let source = stream.clone();
    let task = pump.register_open(io_pool().spawn(async move {
        PreparedStream::prepare(
            &source.source,
            Some(source.info),
            controls,
            (crate::AudioOutput::Device, worker_pump),
            lease,
        )
    }));
    playback.opening = Some(Opening {
        task,
        output: mixer.output_identity(),
        epoch: mixer.audio_epoch(),
        generation: 0,
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !playback.opening.as_ref().unwrap().task.is_finished() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(pump.workers_pending());
    let mut outside = AudioStreamPlayback::default();
    outside.open_async(stream.source.clone(), Some(stream.info), mixer, &player);
    app.world_mut().unwrap().spawn((player, playback, Hidden));
    let runtime = nara_app::RuntimeInstance::start(app).unwrap();
    assert!(runtime.finish().is_ok());
    assert!(!pump.workers_pending());
    assert!(matches!(
        outside.opening.take().unwrap().task.finish(),
        Err(AudioError::OutputChanged)
    ));
}

#[test]
fn delayed_candidate_validates_before_replacement_and_stop_cancels() {
    for (corrupt, stop) in [(false, false), (true, false), (false, true)] {
        let mut m = AudioMixer::mock().unwrap();
        let valid = || AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
        let mut p = AudioStreamPlayer::music(valid());
        let mut playback = AudioStreamPlayback::default();
        playback.update(&p, &mut m, None);
        m.advance_mock(Duration::from_millis(5));
        let before = playback.clock_sample().unwrap();
        m.pump.defer_start();
        p.stream = Some(if corrupt {
            crate::stream::cooperative::tests::bad_packet()
        } else {
            valid()
        });
        playback.update(&p, &mut m, None);
        assert!(playback.preparing.is_some());
        assert_eq!(playback.clock_sample(), Some(before));
        if stop {
            playback.stop();
            playback.update(&p, &mut m, None);
        }
        m.advance_mock(Duration::from_millis(5));
        playback.update(&p, &mut m, None);
        assert!(playback.preparing.is_none());
        if stop {
            assert_eq!(playback.state(), PlaybackState::Stopped);
            assert!(playback.voice.is_none());
        } else if corrupt {
            assert!(playback.error().is_some());
            let after = playback.clock_sample().unwrap();
            assert_eq!(after.0, before.0);
            assert!(after.1 > before.1);
        } else {
            assert!(playback.active_generation > before.0);
            assert!(playback.error().is_none());
        }
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn manual_async_music_replacement_keeps_seek_and_clock_under_pressure() {
    use nara_core::MemoryPressureLevel::{Critical, Nominal};
    let mut mixer = AudioMixer::mock().unwrap();
    let mut player = AudioStreamPlayer::music(
        AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap(),
    );
    player.autoplay = false;
    let mut playback = AudioStreamPlayback::default();
    playback.play();
    playback.update(&player, &mut mixer, None);
    mixer.advance_mock(Duration::from_millis(10));
    let before = playback.clock_sample().unwrap();
    let fixture = crate::stream::test_ogg::OggFile::new();
    let next = AudioStream::from_file(fixture.path()).unwrap();
    player.stream = Some(next.clone());
    playback.play();
    playback.update(&player, &mut mixer, None);
    assert!(playback.opening.is_some());
    mixer.pump.pressure.set(Critical);
    playback.update(&player, &mut mixer, None);
    assert_eq!(playback.clock_sample(), Some(before));
    assert!(playback.opening.is_none());
    let seek = playback.seek(Duration::from_millis(50)).unwrap();
    assert!(playback.clock_sample().is_none());
    mixer.advance_mock(Duration::from_millis(10));
    playback.update(&player, &mut mixer, None);
    let (generation, position) = playback.clock_sample().unwrap();
    assert_eq!(generation, seek);
    assert!(position >= Duration::from_millis(50));
    mixer.pump.pressure.set(Nominal);
    playback.update(&player, &mut mixer, None);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while playback.opening.is_some() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
        playback.update(&player, &mut mixer, None);
    }
    mixer.advance_mock(Duration::from_millis(10));
    assert!(playback.clock_sample().unwrap().0 > seek);
    assert!(Arc::ptr_eq(playback.source.as_ref().unwrap(), &next.source));
    drop((playback, player, next, mixer));
    fixture.cleanup().unwrap();
}

#[test]
fn stop_without_asset_source_is_consumed_once() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mut playback = AudioStreamPlayback::default();
    playback.stop();
    let clip = AssetId::try_from_bytes([1; 16]).unwrap();
    assert!(
        playback
            .resolve_asset(clip, None, &mut mixer, &AudioBusId::SFX)
            .is_none()
    );
    assert_eq!(playback.state(), PlaybackState::Stopped);
    assert!(playback.request.is_none());
    // Tick 2 with assets still None must keep Stopped rather than bouncing to WaitingForClip.
    assert!(
        playback
            .resolve_asset(clip, None, &mut mixer, &AudioBusId::SFX)
            .is_none()
    );
    assert_eq!(playback.state(), PlaybackState::Stopped);
}
