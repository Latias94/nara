#![cfg(not(target_family = "wasm"))]

use std::{
    thread,
    time::{Duration, Instant},
};

use nara_audio::{
    AudioBusId, AudioBusMeter, AudioError, AudioMixer, AudioStream, AudioStreamError,
    AudioStreamFormat, AudioStreamSettings, PlaybackState,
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
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let meter = bgm_meter(&mixer);
        if meter.peak_left.max(meter.peak_right) > 0.002 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "device did not render the stream"
        );
        thread::sleep(millis(5));
    }

    mixer.pause_bus(&AudioBusId::BGM).unwrap();
    thread::sleep(millis(150));
    let paused_at = playback.position();
    thread::sleep(millis(150));
    assert_eq!(playback.position(), paused_at);
    assert_eq!(bgm_meter(&mixer), AudioBusMeter::default());

    mixer.resume_bus(&AudioBusId::BGM).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while playback.position() == paused_at {
        assert!(
            Instant::now() < deadline,
            "device did not resume the stream"
        );
        thread::sleep(millis(5));
    }
    playback.stop(Duration::ZERO);
    assert!(playback.take_error().is_none());
}

#[test]
fn vorbis_stream_plays_from_a_tail_position_and_finishes() {
    let stream = AudioStream::from_bytes(hex_bytes(include_str!("fixtures/tone.ogg.hex"))).unwrap();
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
    advance_until(&mut mixer, |mixer| bgm_meter(mixer).peak_left > 0.01);
    advance_until(&mut mixer, |_| playback.state() == PlaybackState::Finished);
    assert!(playback.take_error().is_none());
}

#[test]
fn opus_plays_an_intro_once_then_loops_and_obeys_bus_pause() {
    let stream = opus();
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

fn opus() -> AudioStream {
    // FFmpeg/libopus encoded 160 ms of stereo audio. The tone moves from left to right at 35 ms.
    AudioStream::from_bytes(hex_bytes(include_str!("fixtures/stereo.opus.hex"))).unwrap()
}

fn looping(start: u64, from: u64, to: u64) -> AudioStreamSettings {
    AudioStreamSettings {
        start_position: millis(start),
        loop_region: Some(millis(from)..millis(to)),
        ..Default::default()
    }
}

fn advance_until(mixer: &mut AudioMixer, ready: impl Fn(&AudioMixer) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !ready(mixer) {
        assert!(
            Instant::now() < deadline,
            "stream did not reach the requested playback state"
        );
        // Kira's worker fills its ring independently of the mock renderer.
        thread::sleep(millis(1));
        mixer.advance_mock(millis(1));
    }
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
