use std::time::Duration;

use kira::{
    Decibels, Easing, PlaybackRate, Tween,
    info::MockInfoBuilder,
    sound::{Sound, SoundData},
};

use crate::{
    AudioBusId, AudioBusMeter, AudioMixer, AudioStream, AudioStreamOptions, AudioStreamSettings,
    PlaybackState, cook_audio,
    mixer::tween,
    stream::{
        test_ogg::{fixture, pages, update_crc},
        transport::{StreamSound, StreamSoundData as WindowSoundData, StreamSoundHandle},
    },
};

use super::*;

type StreamSoundData = WindowSoundData<CooperativeWindow>;

#[cfg(panic = "unwind")]
fn poison<T>(slot: &Mutex<T>) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _guard = lock_slot(slot);
        panic!("injected poison");
    }));
    assert!(slot.is_poisoned());
}

#[cfg(panic = "unwind")]
#[test]
fn poisoned_open_slot_still_delivers_or_cancels_once() {
    let pump = PcmPump::default();
    let open = || pump.register_open(nara_app::tasks::io_pool().spawn(async { Ok(42) }));
    let ready = open();
    poison(&ready.0);
    let _ = ready.is_finished();
    assert_eq!(ready.finish().unwrap(), 42);
    let cancelled = open();
    poison(&cancelled.0);
    poison(&pump.state.cancellations);
    poison(&pump.state.initial_work);
    pump.defer_start();
    pump.begin_close();
    pump.begin_close();
    for task in [cancelled, open()] {
        assert!(task.is_finished());
        assert!(matches!(
            task.finish(),
            Err(crate::AudioError::OutputChanged)
        ));
    }
}

#[cfg(all(panic = "unwind", not(target_family = "wasm")))]
#[test]
fn poisoned_close_allows_reentrant_task_destruction() {
    struct Probe(PcmPump, std::sync::mpsc::Sender<()>);
    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.begin_close();
            let _ = self.1.send(());
        }
    }
    let pump = PcmPump::default();
    let (done, dropped) = std::sync::mpsc::channel();
    let probe = Probe(pump.clone(), done);
    let task = pump.register_open(nara_app::tasks::io_pool().spawn(async { Ok(probe) }));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !task.is_finished() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    poison(&task.0);
    poison(&pump.state.cancellations);
    let close = std::thread::spawn(move || pump.begin_close());
    dropped.recv_timeout(Duration::from_secs(5)).unwrap();
    close.join().unwrap();
    assert!(lock_slot(&task.0).is_none());
}

#[cfg(panic = "unwind")]
#[test]
fn panicking_reader_fails_only_its_own_feeder() {
    use std::io::{self, Cursor, Read, Seek, SeekFrom};
    use std::sync::atomic::{AtomicBool, Ordering};
    use symphonia::core::io::MediaSource;
    struct Reader(Cursor<Vec<u8>>, Arc<AtomicBool>);
    impl Read for Reader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl Seek for Reader {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            assert!(
                !self.1.load(Ordering::Acquire),
                "injected cooperative seek panic"
            );
            self.0.seek(pos)
        }
    }
    impl MediaSource for Reader {
        fn is_seekable(&self) -> bool {
            true
        }
        fn byte_len(&self) -> Option<u64> {
            Some(self.0.get_ref().len() as u64)
        }
    }
    let pump = PcmPump::default();
    let make = |flag| {
        let decoder = StreamDecoder::open(Box::new(Reader(Cursor::new(fixture()), flag))).unwrap();
        let settings = AudioStreamSettings::default()
            .resolve(decoder.info())
            .unwrap();
        StreamSoundData::new(decoder, settings)
            .with_pump(pump.clone())
            .into_stream()
            .unwrap()
    };
    let panic = Arc::new(AtomicBool::new(false));
    let (mut broken, mut bad) = make(panic.clone());
    let (mut healthy, mut good) = make(Arc::default());
    panic.store(true, Ordering::Release);
    bad.seek_to(23000);
    good.seek_to(16000);
    broken.on_start_processing();
    healthy.on_start_processing();
    pump.fill();
    let info = MockInfoBuilder::new().build();
    let mut block = [Frame::ZERO; 128];
    broken.process(&mut block, 1. / 8000., &info);
    assert_eq!(bad.state(), PlaybackState::Failed);
    assert!(matches!(
        bad.pop_error(),
        Some(AudioStreamError::DecoderPanicked)
    ));
    for _ in 0..40 {
        pump.fill();
        healthy.process(&mut block, 1. / 8000., &info);
    }
    assert_eq!(good.state(), PlaybackState::Playing);
    assert!(good.position() > 2.5);
    assert!(block.iter().any(|f| f.left.abs() > 0.01));
}

#[test]
fn cooperative_vorbis_is_bounded_and_loops_through_the_mixer() {
    let stream = AudioStream::from_cooked(cook_audio(&fixture()).unwrap()).unwrap();
    let open = || StreamDecoder::open(stream.source.open().unwrap()).unwrap();
    let mut window = PacketWindow::new(open());
    for index in 0..stream.info.frames {
        window.sample(index).unwrap();
        for packet in [&window.current, &window.previous] {
            assert!(packet.frames.capacity() <= super::super::decode::MAX_PACKET_FRAMES);
        }
    }

    let ms = Duration::from_millis;
    let mut mixer = AudioMixer::mock().unwrap();
    let pump = mixer.pump.clone();
    let mut voice = mixer
        .sound_bus(&AudioBusId::BGM)
        .unwrap()
        .play(
            StreamSoundData::new(
                open(),
                AudioStreamSettings {
                    start_position: ms(2100),
                    loop_region: Some(ms(2200)..ms(2300)),
                    ..Default::default()
                }
                .resolve(stream.info)
                .unwrap(),
            )
            .with_pump(pump.clone()),
        )
        .unwrap();
    let position = |voice: &StreamSoundHandle| Duration::from_secs_f64(voice.position());
    mixer.advance_mock(ms(250));
    assert!(position(&voice.handle).abs_diff(ms(2250)) < ms(1));
    assert!(mixer.meter_snapshot()[&AudioBusId::BGM].peak_left > 0.01);
    mixer.pause_bus(&AudioBusId::BGM).unwrap();
    let paused = position(&voice.handle);
    mixer.advance_mock(ms(350));
    assert_eq!(position(&voice.handle), paused);
    assert_eq!(
        mixer.meter_snapshot()[&AudioBusId::BGM],
        AudioBusMeter::default()
    );
    mixer.resume_bus(&AudioBusId::BGM).unwrap();
    mixer.advance_mock(ms(75));
    assert!(position(&voice.handle).abs_diff(ms(2225)) < ms(1));
    voice.handle.stop(crate::mixer::tween(Duration::ZERO));
    mixer.advance_mock(ms(1));
    assert_eq!(voice.handle.state(), PlaybackState::Stopped);
    assert!(voice.handle.pop_error().is_none());

    let mut tail = mixer
        .sound_bus(&AudioBusId::BGM)
        .unwrap()
        .play(
            StreamSoundData::new(
                open(),
                AudioStreamSettings {
                    start_position: ms(2950),
                    ..Default::default()
                }
                .resolve(stream.info)
                .unwrap(),
            )
            .with_pump(pump.clone()),
        )
        .unwrap();
    mixer.advance_mock(ms(100));
    assert_eq!(tail.handle.state(), PlaybackState::Finished);
    assert_eq!(position(&tail.handle), stream.duration());
    assert!(tail.handle.pop_error().is_none());
}

pub(in crate::stream) fn bad_packet() -> AudioStream {
    let bytes = fixture();
    let mut pages: Vec<_> = pages(&bytes).into_iter().map(<[u8]>::to_vec).collect();
    let setup = &mut pages[1];
    let body = 27 + usize::from(setup[26]);
    let framing_bit = (setup.len() - 1) * 8 + setup.last().unwrap().ilog2() as usize;
    let mode_count = framing_bit - 41 - 6;
    let mut set_bit = |bit: usize, value: bool| {
        let byte = bit / 8;
        if setup.len() <= byte {
            setup.resize(byte + 1, 0);
        }
        let mask = 1 << (bit % 8);
        setup[byte] = (setup[byte] & !mask) | if value { mask } else { 0 };
    };
    // The fixture has one short-block mode encoded as 41 zero bits. Declare three
    // identical modes so that one of the four mode numbers is invalid.
    set_bit(mode_count + 1, true);
    set_bit(framing_bit, false);
    set_bit(framing_bit + 2 * 41, true);
    setup[body - 1] += 10;
    update_crc(setup);

    let first_audio = &mut pages[2];
    let second_packet = 27 + usize::from(first_audio[26]) + usize::from(first_audio[27]);
    first_audio[second_packet] = 0b110;
    update_crc(first_audio);
    AudioStream::from_bytes(pages.concat()).unwrap()
}
#[test]
fn first_packet_error_leaves_the_previous_bgm_playing() {
    let original = AudioStream::from_bytes(fixture()).unwrap();
    let corrupt = bad_packet();
    assert_eq!(corrupt.format(), original.format());
    assert_eq!(corrupt.sample_rate(), original.sample_rate());
    assert!(corrupt.duration() > Duration::from_secs(2));
    let decoder = StreamDecoder::open(corrupt.source.open().unwrap()).unwrap();
    assert!(matches!(
        StreamSoundData::new(
            decoder,
            AudioStreamSettings::default()
                .resolve(corrupt.info)
                .unwrap(),
        )
        .into_sound(),
        Err(AudioStreamError::Decode(_))
    ));

    let mut mixer = AudioMixer::mock().unwrap();
    let settings = AudioStreamSettings {
        start_position: Duration::from_millis(2_100),
        ..Default::default()
    };
    mixer
        .crossfade_bgm(&original, settings, Duration::ZERO)
        .unwrap();
    let original_position = mixer.bgm_playback().unwrap().position();
    assert!(
        mixer
            .crossfade_bgm(&corrupt, AudioStreamSettings::default(), Duration::ZERO)
            .is_err()
    );
    assert_eq!(
        mixer.bgm_playback().unwrap().state(),
        crate::PlaybackState::Playing
    );
    mixer.advance_mock(Duration::from_millis(1));
    assert!(mixer.bgm_playback().unwrap().position() > original_position);
}

#[test]
fn one_service_budget_covers_all_feeders_and_refill_blocks() {
    let pump = PcmPump::default();
    let stream = AudioStream::from_bytes(fixture()).unwrap();
    let mut voices = Vec::new();
    for _ in 0..8 {
        pump.defer_start();
        let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
        voices.push(
            StreamSoundData::new(
                decoder,
                AudioStreamSettings::default().resolve(stream.info).unwrap(),
            )
            .with_pump(pump.clone())
            .into_stream()
            .unwrap(),
        );
    }
    let mut work = Work::default();
    for _ in 0..12 * 8 {
        pump.fill_with(&mut work);
    }
    assert_eq!(work.packets, super::super::decode::PACKET_BUDGET);
    assert!(voices.iter_mut().any(|(_, h)| !h.ready().unwrap()));
    for _ in 0..8 {
        pump.fill();
    }
    assert!(voices.iter_mut().all(|(_, h)| h.ready().unwrap()));
}
#[test]
fn critical_pressure_allows_initial_playback_but_denies_extra_prefetch() {
    let mut mixer = AudioMixer::mock().unwrap();
    let stream = AudioStream::from_bytes(fixture()).unwrap();
    mixer
        .pump
        .pressure
        .set(nara_core::MemoryPressureLevel::Critical);
    mixer.pump.budget = mixer.pump.budget.effective(mixer.pcm_pressure());
    mixer
        .crossfade_bgm(&stream, Default::default(), Duration::ZERO)
        .unwrap();
    mixer.advance_mock(Duration::from_millis(10));
    let before = mixer.bgm_playback().unwrap().position();
    assert!(matches!(
        mixer.crossfade_bgm(&stream, Default::default(), Duration::ZERO),
        Err(crate::AudioError::PrefetchCancelled)
    ));
    mixer.advance_mock(Duration::from_millis(10));
    assert!(mixer.bgm_playback().unwrap().position() > before);
}
#[test]
fn delayed_bad_bgm_preserves_previous_playback() {
    let mut m = AudioMixer::mock().unwrap();
    let original = AudioStream::from_bytes(fixture()).unwrap();
    m.crossfade_bgm(&original, Default::default(), Duration::ZERO)
        .unwrap();
    m.advance_mock(Duration::from_millis(10));
    let before = m.bgm_playback().unwrap().position();
    m.pump.defer_start();
    m.crossfade_bgm(&bad_packet(), Default::default(), Duration::ZERO)
        .unwrap();
    assert!(m.preparing_bgm.is_some());
    m.advance_mock(Duration::from_millis(10));
    m.sync_dsp().unwrap();
    assert!(m.bgm_preparation_error().is_some());
    assert!(m.bgm_playback().unwrap().position() > before);
}
#[test]
fn yielded_bgm_starts_once_unless_cancelled_before_publication() {
    for cancel in [true, false] {
        let mut mixer = AudioMixer::mock().unwrap();
        let stream = AudioStream::from_bytes(fixture()).unwrap();
        mixer
            .crossfade_bgm(&stream, Default::default(), Duration::ZERO)
            .unwrap();
        let settings = AudioStreamSettings {
            start_position: Duration::from_secs(1),
            ..Default::default()
        };
        mixer.pump.defer_start();
        mixer
            .crossfade_bgm(&stream, settings, Duration::ZERO)
            .unwrap();
        assert_eq!(mixer.bgm_playback().unwrap().position(), Duration::ZERO);
        if cancel {
            mixer.cancel_bgm_preparation();
        }
        for _ in 0..2 {
            mixer.advance_mock(Duration::from_millis(10));
        }
        let pos = mixer.bgm_playback().unwrap().position();
        assert_eq!(pos > Duration::from_secs(1), !cancel);
        assert!(pos > Duration::ZERO);
        assert!(mixer.preparing_bgm.is_none());
        assert!(mixer.bgm_preparation_error().is_none());
    }
}
#[test]
fn short_loop_across_adjacent_packets_needs_no_steady_state_seeks() {
    let stream = AudioStream::from_bytes(fixture()).unwrap();
    let mut window = PacketWindow::new(StreamDecoder::open(stream.source.open().unwrap()).unwrap());
    let mut end = 17_000;
    window.sample(end).unwrap();
    end = window.current.start + window.current.frames.len();
    let mut settings = AudioStreamSettings::default().resolve(stream.info).unwrap();
    settings.start = end - 2;
    settings.loop_region = Some(end - 2..end + 2);
    let pump = PcmPump::default();
    let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
    let (mut sound, handle) = StreamSoundData::new(decoder, settings)
        .with_pump(pump.clone())
        .into_stream()
        .unwrap();
    let seeks = || lock_slot(&pump.state.feeders)[0].decoded.packets.seeks;
    let initial = seeks();
    let info = MockInfoBuilder::new().build();
    let dt = 0.5 / f64::from(stream.info.sample_rate);
    for _ in 0..64 * 4 {
        for _ in 0..2 {
            assert!(sound.process_one(dt, &info).left.is_finite());
        }
        pump.fill();
    }
    assert_eq!(seeks(), initial);
    assert_eq!(handle.state(), PlaybackState::Playing);
}

#[test]
fn repeated_stop_and_rapid_crossfade_never_raise_outgoing_gain() {
    let stream = AudioStream::from_bytes(fixture()).unwrap();
    let pump = PcmPump::default();
    let make = |fade_in| {
        let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
        let mut settings = AudioStreamSettings::default().resolve(stream.info).unwrap();
        settings.fade_in = Duration::from_secs(fade_in);
        StreamSoundData::new(decoder, settings)
            .with_pump(pump.clone())
            .into_stream()
            .unwrap()
    };
    let (mut a, mut a_handle) = make(0);
    let (mut b, mut b_handle) = make(1);
    let (mut c, _c_handle) = make(1);
    let stop = |sound: &mut StreamSound<CooperativeWindow>, handle: &mut StreamSoundHandle| {
        let before = sound.gain();
        handle.stop(Tween {
            easing: Easing::InPowi(4),
            ..tween(Duration::from_secs(1))
        });
        sound.on_start_processing();
        assert_eq!(sound.gain(), before);
    };
    let info = MockInfoBuilder::new().build();
    stop(&mut a, &mut a_handle);
    for frame in 0..1_100 {
        pump.fill();
        if frame == 50 {
            stop(&mut b, &mut b_handle);
        }
        if frame == 90 {
            stop(&mut a, &mut a_handle);
            stop(&mut b, &mut b_handle);
        }
        for (sound, fading) in [(&mut a, true), (&mut b, frame >= 50), (&mut c, false)] {
            let before = sound.gain();
            sound.process_one(0.001, &info);
            if fading {
                assert!(sound.gain() <= before);
            } else {
                assert!(sound.gain() >= before);
            }
        }
    }
    assert_eq!(a.gain(), 0.0);
    assert_eq!(b.gain(), 0.0);
    assert_eq!(c.gain(), 1.0);
}

#[test]
fn cooperative_controls_seek_while_paused_and_tween_on_the_voice_clock() {
    let stream = AudioStream::from_bytes(fixture()).unwrap();
    let ms = Duration::from_millis;
    let settings = AudioStreamSettings {
        start_position: ms(2100),
        loop_region: Some(ms(2100)..ms(2500)),
        ..Default::default()
    }
    .resolve(stream.info)
    .unwrap()
    .with_options(AudioStreamOptions {
        pitch: 2.0,
        paused: true,
    })
    .unwrap();
    let decoder = StreamDecoder::open(stream.source.open().unwrap()).unwrap();
    let mut mixer = AudioMixer::mock().unwrap();
    let pump = mixer.pump.clone();
    let mut voice = mixer
        .sound_bus(&AudioBusId::BGM)
        .unwrap()
        .play(StreamSoundData::new(decoder, settings).with_pump(pump))
        .unwrap()
        .handle;

    assert_eq!(voice.state(), PlaybackState::Paused);
    assert_eq!(Duration::from_secs_f64(voice.position()), ms(2100));
    voice.seek_to(17_200);
    voice.set_pitch(PlaybackRate(0.5), tween(ms(40)));
    mixer.advance_mock(ms(100));
    assert_eq!(Duration::from_secs_f64(voice.position()), ms(2150));
    assert_eq!(
        mixer.meter_snapshot()[&AudioBusId::BGM],
        AudioBusMeter::default()
    );

    voice.set_paused(false);
    mixer.advance_mock(ms(40));
    assert!(Duration::from_secs_f64(voice.position()).abs_diff(ms(2200)) < ms(1));
    assert!(mixer.meter_snapshot()[&AudioBusId::BGM].peak_left > 0.01);
    voice.set_volume(Decibels::SILENCE, tween(ms(20)));
    mixer.advance_mock(ms(40));
    assert!(Duration::from_secs_f64(voice.position()).abs_diff(ms(2220)) < ms(1));
    assert_eq!(
        mixer.meter_snapshot()[&AudioBusId::BGM],
        AudioBusMeter::default()
    );
    assert!(voice.pop_error().is_none());
}

#[cfg(panic = "unwind")]
#[test]
fn poisoned_feeder_registry_still_accepts_new_windows() {
    let stream = AudioStream::from_bytes(fixture()).unwrap();
    let pump = PcmPump::default();
    poison(&pump.state.feeders);
    let settings = AudioStreamSettings::default().resolve(stream.info).unwrap();
    let (_sound, _handle) =
        StreamSoundData::new(crate::stream::open_decoder(&stream).unwrap(), settings)
            .with_pump(pump.clone())
            .into_sound()
            .unwrap();
    assert_eq!(lock_slot(&pump.state.feeders).len(), 1);
}
