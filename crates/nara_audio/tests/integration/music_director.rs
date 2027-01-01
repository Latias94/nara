use MusicQuantization::*;
use nara_asset::{Assets, allocate_anonymous_handle};
use nara_audio::*;
fn setup(rate: u32, bpm: u32) -> (MusicDirector, AudioMixer) {
    let mut mixer = AudioMixer::mock().unwrap();
    if rate != 48000 {
        assert!(mixer.set_mock_sample_rate(rate));
    }
    let mut clips = Assets::default();
    let handle = allocate_anonymous_handle().unwrap();
    clips.insert(handle, AudioClip::from_mono_f32(32000, &[0.1; 64]).unwrap());
    let deck = MusicDeck::new(
        MusicClock::new(120., 4).unwrap(),
        vec![MusicStemSpec {
            name: "bed".into(),
            clip: handle,
            initial_weight: 0.,
        }],
        vec![MusicStateMix::new("a", [0.]), MusicStateMix::new("b", [1.])],
    )
    .unwrap();
    let rule = MusicRule {
        from: None,
        to: 1,
        quantize: NextBeat,
        fade_frames: 0,
        stinger: None,
    };
    let score = MusicScore {
        tempo: TempoDef {
            bpm_numerator: bpm,
            ..Default::default()
        },
        initial_state: 0,
        segments: vec![MusicSegment {
            state: 0,
            sample_rate: 32000,
            start_frame: 0,
            end_frame: 64,
            loop_range: None,
            markers: vec![MusicMarker { id: 7, frame: 27 }],
        }],
        transitions: vec![
            rule,
            MusicRule {
                from: Some(0),
                to: 0,
                stinger: Some(0),
                quantize: NextMarker(7),
                ..rule
            },
        ],
        default_transition: Some(rule),
        stingers: vec![MusicStinger {
            clip: handle,
            gain: 1.,
        }],
    };
    let mut d = MusicDirector::new(deck, score, rate).unwrap();
    d.start(&mut mixer, &clips).unwrap();
    (d, mixer)
}
#[test]
fn split_at_exact_non_aligned_frame_and_cancel_linked_stinger() {
    for rate in [44100, 48000, 96000] {
        for block in [128, 256, 512] {
            let (mut d, mut m) = setup(rate, 127);
            let marker = d.request(0).unwrap();
            assert_eq!(marker, (27 * rate as u64 + 16000) / 32000);
            d.cancel();
            let frame = d.request(1).unwrap();
            assert_eq!(m.causal_snapshot().music.transition_frame, Some(frame));
            assert_ne!(frame % 128, 0);
            let mut offset = 0;
            while offset < frame + 7 {
                let count = block.min(frame + 7 - offset);
                let mut pcm = vec![0.; count as usize * 2];
                assert!(m.render_mock_pcm(&mut pcm));
                for (i, s) in pcm.as_chunks::<2>().0.iter().enumerate() {
                    assert_eq!(
                        s[0] > 0.01,
                        offset + i as u64 >= frame,
                        "{rate} {offset} {i}"
                    );
                }
                offset += count;
            }
            assert_eq!(d.last_transition_frame(), Some(frame));
            assert_eq!(d.stinger_starts(), 0);
            assert_eq!(d.estimated_audible_frame(&m), None);
            assert_eq!(m.causal_snapshot().music.state_id, Some(1));
        }
    }
}
#[test]
fn thousand_prepared_transitions_have_no_accumulated_drift() {
    let (mut d, mut m) = setup(44100, 127);
    let mut last = 0;
    let mut pcm = vec![0.; 2 * 21000];
    for beat in 1..=1000 {
        let expected = (beat * 60 * 44100 + 63) / 127;
        let state = (beat % 2) as u32;
        let target = d.request(state).unwrap();
        assert_eq!(expected, target);
        assert!(m.render_mock_pcm(&mut pcm[..(target - last) as usize * 2]));
        assert_eq!(d.last_transition_frame(), Some(expected));
        assert_eq!(d.snapshot().state_id, Some(state));
        last = target;
    }
    let t = MusicTransport::new(
        44100,
        0,
        TempoDef {
            bpm_numerator: 127,
            bpm_denominator: 1,
            beats_per_bar: 3,
        },
    )
    .unwrap();
    for beat in 1..=1000 {
        assert_eq!(
            t.next(t.frame(beat - 1).unwrap(), NextBeat).unwrap(),
            (beat * 60 * 44100 + 63) / 127
        );
    }
    assert_eq!(
        t.next(0, NextHalfBar).unwrap(),
        (3 * 60 * 44100 + 127) / 254
    );
    assert_eq!(t.next(0, NextBars(2)).unwrap(), t.frame(6).unwrap());
    assert!(t.frame(u64::MAX).is_err());
}
#[test]
fn marker_and_rate_change() {
    let (mut d, mut m) = setup(48000, 127);
    let marker = d.request(0).unwrap();
    m.render_mock_pcm(&mut [0.; 128]);
    assert_eq!(d.last_transition_frame(), Some(marker));
    assert_eq!(d.stinger_starts(), 1);
    d.request(1).unwrap();
    for rate in [96000, 44100] {
        m.set_mock_sample_rate(rate);
        m.render_mock_pcm(&mut [0.; 128]);
        assert!(
            d.scheduled_frame()
                .unwrap()
                .abs_diff((rate as u64 * 60 + 63) / 127)
                <= 1
        );
    }
}
#[cfg(not(target_family = "wasm"))]
#[test]
fn missed_prefetch_defers_and_starved_stream_rejoins_without_restarting() {
    let (mut d, mut m) = setup(48000, 120);
    let stream = super::mock_stream::opus();
    let n = stream.frame_count();
    let target = d
        .request_stream(1, MusicPrefetch::from_stream(stream))
        .unwrap();
    m.render_mock_pcm(&mut vec![0.; (target as usize + 1) * 2]);
    d.update().unwrap();
    assert_eq!(d.snapshot().state_id, Some(0));
    assert_eq!(d.scheduled_frame(), Some(48000));
    let limits = m.voice_limits();
    m.set_voice_limits(VoiceAdmissionLimits {
        streams: 0,
        ..limits
    })
    .unwrap();
    assert!(d.waiting_mut().unwrap().prime(&m, 0..n).is_err());
    m.set_voice_limits(limits).unwrap();
    d.waiting_mut().unwrap().prime(&m, 0..n).unwrap();
    d.update().unwrap();
    m.render_mock_pcm(&mut vec![0.; 60000]);
    d.update().unwrap();
    assert_eq!(d.last_transition_frame(), Some(48000));
    assert!(d.playing_stream().unwrap().missing_frames() > 0);
    m.render_mock_pcm(&mut [0.; 256]);
    assert_eq!(d.playing_stream().unwrap().resynchronizations(), 1);
    assert_eq!(d.rendered_frame(), 54129);
}

#[test]
fn transition_matrix_and_fractional_tempo() {
    let wildcard = MusicRule {
        from: None,
        to: 1,
        quantize: NextBar,
        fade_frames: 24,
        stinger: None,
    };
    let exact = MusicRule {
        from: Some(0),
        quantize: Immediate,
        ..wildcard
    };
    let mut score = MusicScore {
        tempo: TempoDef {
            bpm_numerator: 255,
            bpm_denominator: 2,
            beats_per_bar: 4,
        },
        initial_state: 0,
        segments: vec![],
        transitions: vec![wildcard, exact],
        default_transition: None,
        stingers: vec![],
    };
    assert_eq!(score.transition(0, 1), Ok(exact));
    assert_eq!(score.transition(1, 1), Ok(wildcard));
    assert_eq!(score.transition(1, 0), Err(MusicError::NoTransition));
    score.default_transition = Some(wildcard);
    assert_eq!(score.transition(1, 0).unwrap().to, 0);
    let transport = MusicTransport::new(44100, 37, score.tempo).unwrap();
    let mut frame = 37;
    for bar in 1..=1000 {
        frame = transport.next(frame, NextBar).unwrap();
        assert_eq!(frame, 37 + (bar * 4 * 60 * 44100 * 2 + 127) / 255);
    }
}

#[cfg(feature = "authoring")]
fn ramp_score(distinct: bool, mode: MusicQuantization) -> (MusicDirector, AudioMixer) {
    let asset = AudioMixAsset::from_ron(
        r#"(
        version:1, music:Some((
            tempo:(bpm_numerator:600,bpm_denominator:1,beats_per_bar:1),initial_state:"a",
            stems:[(name:"bed",clip:"0193a100-1111-7000-8000-000000000002")],
            segments:[(name:"verse",start_frame:0,end_frame:10000,
                loop_start:Some(1000),loop_end:Some(6000),markers:[(name:"hit",frame:1500)])],
            states:[(name:"a",segment:"verse",weights:{"bed":1.0}),
                    (name:"b",segment:"verse",weights:{"bed":1.0})],
            transitions:[(from:"a",to:"b",fade_ms:10.0),(from:"a",to:"a")]
        ))
    )"#,
    )
    .unwrap();
    let mut score =
        MusicScore::from_definition(asset.source().music.as_ref().unwrap(), 48000, 48000, vec![])
            .unwrap();
    score.transitions[0].quantize = Immediate;
    score.transitions[1].quantize = mode;
    if distinct {
        score.segments[1].start_frame = 100;
        score.segments[1].loop_range = None;
    }
    let mut clips = Assets::default();
    let h = allocate_anonymous_handle().unwrap();
    let samples: Vec<_> = (0..10000).map(|i| i as f32 / 10000.).collect();
    clips.insert(h, AudioClip::from_mono_f32(48000, &samples).unwrap());
    let deck = MusicDeck::new(
        MusicClock::new(600., 1).unwrap(),
        vec![MusicStemSpec {
            name: "bed".into(),
            clip: h,
            initial_weight: 1.,
        }],
        vec![MusicStateMix::new("a", [1.]), MusicStateMix::new("b", [1.])],
    )
    .unwrap();
    let mut d = MusicDirector::new(deck, score, 48000).unwrap();
    let mut m = AudioMixer::mock().unwrap();
    d.start(&mut m, &clips).unwrap();
    (d, m)
}
#[cfg(feature = "authoring")]
#[test]
fn ramp_does_not_restart_at_bar_and_new_segment_advances_independently() {
    for different in [false, true] {
        let (mut d, mut m) = ramp_score(different, NextBar);
        assert_eq!(d.request(1).unwrap(), 4800);
        let mut pcm = vec![0.; 12000];
        m.render_mock_pcm(&mut pcm);
        assert!((pcm[9600] - 0.48).abs() < 1e-5);
        assert!((pcm[11000] - if different { 0.08 } else { 0.55 }).abs() < 1e-5);
    }
}
#[cfg(feature = "authoring")]
#[test]
fn namx_loop_repeats_only_subrange_and_quantizes_marker_after_wrap() {
    let (mut d, mut m) = ramp_score(false, NextMarker(0));
    let mut pcm = vec![0.; 12008];
    m.render_mock_pcm(&mut pcm);
    assert!((pcm[12000] - 0.1).abs() < 1e-5);
    assert_eq!(d.request(1).unwrap(), 6500);
    m.render_mock_pcm(&mut [0.; 1024]);
    assert_eq!(d.last_transition_frame(), Some(6500));
}
#[cfg(all(feature = "authoring", not(target_family = "wasm")))]
#[test]
fn immediate_prefetch_cannot_steal_the_next_bar_stream() {
    let (mut d, mut m) = ramp_score(false, NextBar);
    for state in [0, 1] {
        let stream = super::mock_stream::opus();
        let frames = stream.frame_count();
        let mut p = MusicPrefetch::from_stream(stream);
        p.prime(&m, 0..frames).unwrap();
        d.request_stream(state, p).unwrap();
    }
    m.render_mock_pcm(&mut [0.; 128]);
    assert_eq!(d.last_transition_frame(), None);
    m.render_mock_pcm(&mut vec![0.; 9600]);
    d.update().unwrap();
    assert_eq!(d.last_transition_frame(), Some(4800));
    assert!(d.playing_stream().is_some());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn downward_rate_change_does_not_report_missing_pcm_at_the_boundary() {
    let (mut director, mut mixer) = setup(48000, 120);
    let stream = super::mock_stream::opus();
    let frames = stream.frame_count();
    let mut prefetch = MusicPrefetch::from_stream(stream);
    prefetch.prime(&mixer, 0..frames).unwrap();
    let target = director.request_stream(1, prefetch).unwrap();
    // Two output frames past the entry round back to the entry at 8 kHz.
    mixer.render_mock_pcm(&mut vec![0.; (target as usize + 2) * 2]);
    director.update().unwrap();
    assert!(mixer.set_mock_sample_rate(8000));
    mixer.render_mock_pcm(&mut [0.; 8]);
    let playing = director.playing_stream().unwrap();
    assert_eq!(playing.missing_frames(), 0);
    assert_eq!(playing.resynchronizations(), 0);
}
