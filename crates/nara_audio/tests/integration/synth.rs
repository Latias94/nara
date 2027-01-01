use std::time::Duration;

use nara_audio::{AudioBusId, AudioClip, AudioClipError, AudioMixer, synth::*};

const RATE: u32 = 48_000;

#[test]
fn constructors_reject_invalid_metadata_before_generating_audio() {
    for rate in [0, 192_001, u32::MAX] {
        for result in [
            AudioClip::from_mono_f32(rate, &[0.0]),
            AudioClip::from_stereo_f32(rate, &[[0.0; 2]]),
            AudioClip::from_fn(rate, Duration::from_secs(1), |_| unreachable!()),
        ] {
            assert!(matches!(result, Err(AudioClipError::InvalidSampleRate(r)) if r == rate));
        }
    }
    for result in [
        AudioClip::from_mono_f32(RATE, &[]),
        AudioClip::from_stereo_f32(RATE, &[]),
        AudioClip::from_fn(RATE, Duration::ZERO, |_| unreachable!()),
        AudioClip::from_fn(RATE, Duration::from_nanos(1), |_| unreachable!()),
    ] {
        assert!(matches!(result, Err(AudioClipError::Empty)));
    }
    for duration in [Duration::MAX, Duration::from_secs(16_777_217)] {
        assert!(matches!(
            AudioClip::from_fn(1, duration, |_| unreachable!()),
            Err(AudioClipError::StaticPcmLimit)
        ));
    }
    assert!(AudioClip::from_mono_f32(192_000, &[0.0]).is_ok());
}

#[test]
fn constructors_reject_non_finite_samples_in_either_channel() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        for result in [
            AudioClip::from_mono_f32(RATE, &[0.0, bad]),
            AudioClip::from_stereo_f32(RATE, &[[bad, 0.0]]),
            AudioClip::from_stereo_f32(RATE, &[[0.0, bad]]),
            AudioClip::from_fn(RATE, Duration::from_millis(1), |_| [0.0, bad]),
        ] {
            assert!(matches!(result, Err(AudioClipError::NonFiniteSamples)));
        }
    }
}

#[test]
fn generated_frames_use_elapsed_seconds_and_preserve_channel_order() {
    let clip = AudioClip::from_fn(4, Duration::from_millis(500), |t| {
        [t as f32, (1.0 - t) as f32]
    })
    .unwrap();
    let stereo = AudioClip::from_stereo_f32(4, &[[0.0, 1.0], [0.25, 0.75]]).unwrap();
    assert!(clip.same_content(&stereo));
    assert_eq!(clip.sample_rate(), 4);
    assert_eq!(clip.frame_count(), 2);
    assert_eq!(clip.duration(), Duration::from_millis(500));
    assert_eq!(clip.sample_frame(1), Some([0.25, 0.75]));
    assert_eq!(clip.sample_frame(2), None);
}

#[test]
fn oscillator_keeps_phase_across_blocks_and_pitch_changes() {
    for (wave, expected) in [
        (Waveform::Sine, [0.0, 1.0, 0.0, -1.0]),
        (Waveform::Triangle, [-1.0, 0.0, 1.0, 0.0]),
        (Waveform::Saw, [-1.0, -0.5, 0.0, 0.5]),
        (Waveform::Square, [1.0, 1.0, -1.0, -1.0]),
        (Waveform::Pulse(0.25), [1.0, -1.0, -1.0, -1.0]),
    ] {
        let mut osc = Oscillator::new(8, wave);
        let mut samples = [0.0; 4];
        osc.render_mono(2.0, &mut samples[..2]);
        osc.render_mono(2.0, &mut samples[2..]);
        for (actual, target) in samples.into_iter().zip(expected) {
            assert!((actual - target).abs() < 1e-6);
        }
        osc.sample_at(4.0);
        assert!((osc.sample_at(1.0) - expected[2]).abs() < 1e-6);
    }
}

#[test]
fn declick_and_normalize_bound_the_peak_and_silence_both_ends() {
    let mut samples = [0.0; 1000];
    Oscillator::new(RATE, Waveform::Saw).render_mono(440.0, &mut samples);
    assert!(samples[0].abs() > 0.5 && samples[999].abs() > 0.5);
    declick_mono(&mut samples, RATE, 0.002);
    normalize_peak_mono(&mut samples, 0.8);
    assert!(samples.iter().all(|s| s.is_finite()));
    assert!(samples[0].abs() < 1e-4 && samples[999].abs() < 1e-4);
    let peak = samples.iter().map(|s| s.abs()).fold(0.0, f32::max);
    assert!((peak - 0.8).abs() < 1e-4);

    let mut stereo = [[-0.25, 0.5]; 5];
    declick_stereo(&mut stereo, RATE, 1.0);
    normalize_peak_stereo(&mut stereo, 2.0);
    assert_eq!(stereo[0], [0.0; 2]);
    assert_eq!(stereo[4], [0.0; 2]);
    assert_eq!(stereo[2], [-0.5, 1.0]);
    normalize_peak_stereo(&mut stereo, -1.0);
    normalize_peak_stereo(&mut stereo, 1.0);
    assert_eq!(stereo, [[0.0; 2]; 5]);
}

#[test]
fn envelope_releases_from_the_current_attack_or_decay_level() {
    let env = Adsr {
        attack_secs: 0.5,
        decay_secs: 0.5,
        sustain: 0.5,
        release_secs: 0.5,
    };
    assert_eq!(env.evaluate(0.0, 1.0), 0.0);
    assert_eq!(env.evaluate(0.5, 1.0), 1.0);
    assert_eq!(env.evaluate(1.5, 2.0), 0.5);
    assert_eq!(env.evaluate(0.5, 0.25), 0.25);
    assert_eq!(env.evaluate(1.0, 0.75), 0.375);
    assert_eq!(env.evaluate(1.25, 0.75), 0.0);
    for invalid in [f32::NAN, f32::INFINITY, -1.0, 0.0, 4.0] {
        let env = Adsr {
            sustain: invalid,
            attack_secs: invalid,
            ..env
        };
        assert!((0.0..=1.0).contains(&env.evaluate(1.5, 2.0)));
    }
}

#[test]
fn exponential_glide_has_a_geometric_midpoint_and_monotonic_pitch() {
    let glide = PitchGlide {
        start_hz: 110.0,
        end_hz: 440.0,
        duration_secs: 1.0,
        curve: GlideCurve::Exponential,
    };
    assert_eq!(glide.evaluate(0.0), 110.0);
    assert_eq!(glide.evaluate(f32::NAN), 110.0);
    assert_eq!(
        PitchGlide {
            duration_secs: f32::NAN,
            ..glide
        }
        .evaluate(0.5),
        440.0
    );
    assert!((glide.evaluate(0.5) - 220.0).abs() < 1e-4);
    assert_eq!(glide.evaluate(1.0), 440.0);
    for i in 0..1000 {
        assert!(glide.evaluate(i as f32 / 1000.0) < glide.evaluate((i + 1) as f32 / 1000.0));
    }
    assert_eq!(
        PitchGlide {
            curve: GlideCurve::Linear,
            ..glide
        }
        .evaluate(0.5),
        275.0
    );
}

#[test]
fn one_pole_filters_separate_sines_above_and_below_cutoff() {
    fn rms(mut filter: OnePoleFilter, hz: f32) -> f32 {
        let mut samples = [0.0; 4800];
        Oscillator::new(RATE, Waveform::Sine).render_mono(hz, &mut samples);
        filter.process_buffer(&mut samples);
        // Measure complete cycles once the filter has settled.
        (samples[2400..].iter().map(|x| x * x).sum::<f32>() / 2400.0).sqrt()
    }
    let low = OnePoleFilter::low_pass(RATE, 1000.0);
    let high = OnePoleFilter::high_pass(RATE, 1000.0);
    assert!(rms(low.clone(), 100.0) > 0.65 && rms(low, 10_000.0) < 0.1);
    assert!(rms(high.clone(), 100.0) < 0.1 && rms(high, 10_000.0) > 0.65);
}

#[test]
fn layering_respects_offsets_and_overlapping_release_tails() {
    let mut mix = [1.0; 3];
    mix_add_mono(&mut mix, &[1.0, 2.0, 3.0], 0.5, 1);
    mix_add_mono(&mut mix, &[2.0], 1.0, usize::MAX);
    assert_eq!(mix, [1.0, 1.5, 2.0]);

    let first = NoteEvent {
        start: Duration::ZERO,
        gate: Duration::from_millis(250),
        frequency_hz: 4.0,
        gain: 0.25,
    };
    let second = NoteEvent {
        start: first.gate,
        ..first
    };
    let env = Adsr {
        attack_secs: 0.0,
        decay_secs: 0.0,
        sustain: 1.0,
        release_secs: 0.25,
    };
    let render = |notes: &[NoteEvent]| render_note_sequence(16, notes, Waveform::Square, env);
    let clip = render(&[second, first]).unwrap();
    assert_eq!(clip.frame_count(), 12);
    assert_eq!(clip.sample_frame(4), Some([0.5; 2]));
    assert_eq!(clip.sample_frame(11), Some([-0.0625; 2]));
    assert!(matches!(render(&[]), Err(AudioClipError::Empty)));
    let late = NoteEvent {
        start: Duration::from_secs(1_048_576),
        ..first
    };
    assert!(matches!(
        render(&[late]),
        Err(AudioClipError::StaticPcmLimit)
    ));
}

#[test]
fn mock_mixer_advances_synthesized_pcm_and_finishes_after_the_last_frame() {
    let mut osc = Oscillator::new(RATE, Waveform::Sine);
    let clip = AudioClip::from_fn(RATE, Duration::from_millis(100), |_| {
        [osc.sample_at(440.0) * 0.5; 2]
    })
    .unwrap();
    let mut mixer = AudioMixer::mock().unwrap();
    let voice = mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    mixer.advance_mock(Duration::from_millis(40));
    let position = voice.position();
    assert!(voice.is_playing() && position.as_millis().abs_diff(40) <= 5);
    let peak = mixer.meter_snapshot()[&AudioBusId::SFX];
    assert!(peak.peak_left > 0.1 && peak.peak_right > 0.1);
    mixer.advance_mock(Duration::from_millis(55));
    assert!(voice.is_playing() && voice.position() > position);
    mixer.advance_mock(Duration::from_millis(15));
    assert!(voice.is_finished());
    mixer.advance_mock(Duration::from_millis(20));
    let peak = mixer.meter_snapshot()[&AudioBusId::SFX];
    assert_eq!((peak.peak_left, peak.peak_right), (0.0, 0.0));
}

#[test]
fn integer_periods_wrap_exactly_at_half_and_full_cycles() {
    for period in [10, 20, 48] {
        let hz = RATE as f32 / period as f32;
        let mut saw = Oscillator::new(RATE, Waveform::Saw);
        let mut square = Oscillator::new(RATE, Waveform::Square);
        for i in 0..period * 100 {
            let k = i % period;
            assert_eq!(
                saw.sample_at(hz),
                (2.0 * k as f64 / period as f64 - 1.0) as f32
            );
            assert_eq!(
                square.sample_at(hz),
                if k < period / 2 { 1.0 } else { -1.0 }
            );
        }
    }
}

#[test]
fn pulse_silences_invalid_duty_and_clamps_finite_duty() {
    for (duty, expected) in [
        (f32::NAN, 0.),
        (f32::INFINITY, 0.),
        (f32::NEG_INFINITY, 0.),
        (-1., -1.),
        (2., 1.),
    ] {
        let mut osc = Oscillator::new(RATE, Waveform::Pulse(duty));
        assert!((0..20).all(|_| osc.sample_at(4800.) == expected));
    }
}

#[test]
fn half_frame_gate_and_release_use_the_rounded_frame_bounds() {
    // At 8 Hz both the 1.5-frame gate and 1.5-frame tail round to two frames.
    let note = NoteEvent {
        start: Duration::from_millis(63),
        gate: Duration::from_micros(187_500),
        frequency_hz: 0.,
        gain: 1.,
    };
    for (attack, expected) in [
        (0.5, [0., 0., 0.25, 0.5, 0.25]),
        (0., [0., 1., 0.75, 0.5, 0.25]),
    ] {
        let env = Adsr {
            attack_secs: attack,
            decay_secs: 0.5,
            sustain: 0.,
            release_secs: 0.1875,
        };
        let clip = render_note_sequence(8, &[note], Waveform::Square, env).unwrap();
        assert_eq!(clip.frame_count(), expected.len());
        for (i, level) in expected.into_iter().enumerate() {
            assert_eq!(clip.sample_frame(i), Some([level; 2]));
        }
    }
}
