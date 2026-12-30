use kira::{Frame, sound::static_sound::StaticSoundData};

use crate::{
    AudioMixAsset, AudioMixSource, AudioSendId, FilterMode, ReverbSendConfig, ReverbSendDef,
};

use super::*;

fn play(mixer: &mut AudioMixer, rate: u32, frames: impl IntoIterator<Item = Frame>) {
    mixer
        .sound_bus(&AudioBusId::SFX)
        .unwrap()
        .play(StaticSoundData {
            sample_rate: rate,
            frames: frames.into_iter().collect(),
            settings: Default::default(),
            slice: None,
        })
        .unwrap();
}

fn render(mixer: &mut AudioMixer, output: &mut [f32]) {
    let renderer = mixer.backend.mock_renderer();
    renderer.on_start_processing();
    renderer.process(output, 2);
}

#[test]
fn mock_stream_repeats_pcm_positions_and_finish_at_identical_ticks() {
    use std::time::Duration;

    use crate::{AudioStream, AudioStreamSettings, PlaybackState, stream::test_ogg::fixture};

    let stream = AudioStream::from_bytes(fixture()).unwrap();
    let replay = || {
        let mut mixer = AudioMixer::mock().unwrap();
        let mut playback = mixer
            .play_stream(
                &stream,
                &AudioBusId::BGM,
                AudioStreamSettings {
                    start_position: Duration::from_millis(2_100),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut trace = Vec::new();
        for elapsed in [1, 7, 11, 17] {
            mixer.advance_mock(Duration::from_millis(elapsed));
            let mut block = [0.0; 96];
            render(&mut mixer, &mut block);
            trace.push((
                playback.position(),
                playback.state(),
                block.map(f32::to_bits),
            ));
            if elapsed == 7 {
                playback.seek(Duration::from_millis(2_975)).unwrap();
            }
        }
        assert_eq!(trace[0].0, Duration::from_millis(2_102));
        assert_eq!(trace[2].1, PlaybackState::Playing);
        assert_eq!(trace[3].0, stream.duration());
        assert_eq!(trace[3].1, PlaybackState::Finished);
        assert!(
            trace[0]
                .2
                .iter()
                .any(|bits| f32::from_bits(*bits).abs() > 0.01)
        );
        assert!(playback.take_error().is_none());
        trace
    };
    assert_eq!(replay(), replay());
}

#[test]
fn renderer_rejects_a_pending_chain_at_the_wrong_rate_until_mixer_sync() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mix = AudioMixAsset::try_from(AudioMixSource {
        master: crate::MasterDef {
            effects: vec![BusEffectConfig::Delay {
                delay_seconds: 0.001,
                feedback: 0.0,
                damping_hz: None,
                mix: 1.0,
            }],
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    mixer.apply_mix(&mix).unwrap(); // Prepared at 48 kHz, with no render callback yet.
    mixer.backend.mock_renderer().on_change_sample_rate(32_000);
    use crate::realtime::FormatState;
    assert_eq!(
        mixer.render_control().unwrap().format_state(),
        FormatState::AwaitingDsp
    );
    play(&mut mixer, 32_000, [Frame::from_mono(0.5); 256]);
    let mut dry = [0.0; 32];
    render(&mut mixer, &mut dry);
    assert_eq!(dry, [0.; 32]); // The pending 48 kHz chain was neither adopted nor resized.

    mixer.sync_dsp().unwrap();
    assert_eq!(
        mixer.render_control().unwrap().format_state(),
        FormatState::Prepared
    );
    let mut wet = [0.0; 128];
    render(&mut mixer, &mut wet);
    assert_eq!(
        mixer.render_control().unwrap().format_state(),
        FormatState::Running
    );
    assert_eq!(&wet[..64], &[0.0; 64]);
    assert_eq!(&wet[64..], &[0.5; 64]); // The control thread prepared a 32-frame delay.

    mixer.backend.mock_renderer().on_change_sample_rate(48_000);
    render(&mut mixer, &mut dry);
    assert_eq!(dry, [0.; 32]);
    mixer.sync_dsp().unwrap();
    render(&mut mixer, &mut wet);
    assert_eq!(&wet[..96], &[0.0; 96]);
    assert_eq!(&wet[96..], &[0.5; 32]);
}

#[test]
fn automatic_dsp_sync_reports_the_first_failure_until_the_format_recovers() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mix = AudioMixAsset::try_from(AudioMixSource {
        master: crate::MasterDef {
            effects: vec![BusEffectConfig::Delay {
                delay_seconds: 1.0,
                feedback: 0.0,
                damping_hz: None,
                mix: 1.0,
            }],
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    mixer.apply_mix(&mix).unwrap();
    mixer
        .backend
        .mock_renderer()
        .on_change_sample_rate(8_000_000);
    mixer.advance_mock(Duration::ZERO);
    let first = mixer.dsp_error().unwrap().to_owned();
    assert!(first.contains("budget"));

    mixer
        .backend
        .mock_renderer()
        .on_change_sample_rate(9_000_000);
    assert!(matches!(
        mixer.sync_dsp(),
        Err(AudioError::DspMemoryBudgetExceeded { .. })
    ));
    assert_eq!(mixer.dsp_error(), Some(first.as_str()));

    mixer.backend.mock_renderer().on_change_sample_rate(48_000);
    mixer.advance_mock(Duration::ZERO);
    assert!(mixer.dsp_error().is_none());
}

#[test]
fn high_pass_stays_bounded_when_swept_away_from_nyquist_at_32_khz() {
    let mut mixer = AudioMixer::mock().unwrap();
    mixer.backend.mock_renderer().on_change_sample_rate(32_000);
    let mix = AudioMixAsset::try_from(AudioMixSource {
        master: crate::MasterDef {
            effects: vec![BusEffectConfig::Filter {
                mode: FilterMode::HighPass,
                cutoff_hz: 20_000.0,
                resonance: 0.0,
                mix: 1.0,
            }],
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    mixer.apply_mix(&mix).unwrap();
    play(
        &mut mixer,
        32_000,
        (0..64_000).map(|i| Frame::from_mono(if i % 2 == 0 { 0.5 } else { -0.5 })),
    );

    let assert_bounded = |mixer: &mut AudioMixer, blocks| {
        let mut output = [0.0_f32; 256];
        for _ in 0..blocks {
            render(mixer, &mut output);
            assert!(output.iter().all(|x| x.is_finite() && x.abs() < 0.8));
        }
        output[254].abs()
    };
    assert!(assert_bounded(&mut mixer, 180) > 0.4);
    for cutoff in [1_000.0, 20_000.0, 1_000.0] {
        mixer
            .set_filter_cutoff(&AudioBusId::MASTER, 0, cutoff, Duration::from_millis(10))
            .unwrap();
        assert!(assert_bounded(&mut mixer, 60) > 0.4);
    }
}

#[test]
fn master_filter_and_send_return_recover_after_nonfinite_and_extreme_pcm() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mix = AudioMixAsset::try_from(AudioMixSource {
        master: crate::MasterDef {
            effects: vec![BusEffectConfig::Filter {
                mode: FilterMode::LowPass,
                cutoff_hz: 2_000.0,
                resonance: 0.0,
                mix: 1.0,
            }],
            ..Default::default()
        },
        reverb_sends: vec![ReverbSendDef {
            name: "room".into(),
            config: ReverbSendConfig {
                pre_filter_hz: Some(18_000.0),
                feedback: 0.0,
                ..Default::default()
            },
        }],
        ..Default::default()
    })
    .unwrap();
    mixer.apply_mix(&mix).unwrap();
    mixer
        .set_bus_send_level(
            &AudioBusId::SFX,
            &AudioSendId::new("room"),
            1.0,
            Duration::ZERO,
        )
        .unwrap();
    play(
        &mut mixer,
        48_000,
        [Frame::new(f32::NAN, f32::INFINITY); 384]
            .into_iter()
            .chain([Frame::new(f32::MAX, -f32::MAX); 384]),
    );
    let mut block = [0.0_f32; 256];
    for _ in 0..400 {
        render(&mut mixer, &mut block);
        assert!(block.iter().all(|x| x.is_finite()));
    }
    assert!(block.iter().all(|x| x.abs() < 1e-6));

    play(
        &mut mixer,
        48_000,
        std::iter::once(Frame::from_mono(0.8)).chain([Frame::ZERO; 127]),
    );
    render(&mut mixer, &mut block);
    let peak = |block: &[f32]| block.iter().map(|x| x.abs()).fold(0.0_f32, f32::max);
    let dry = peak(&block);
    assert!((0.05..0.3).contains(&dry), "{dry}");
    let wet = (1..45)
        .map(|_| {
            render(&mut mixer, &mut block);
            assert!(block.iter().all(|x| x.is_finite()));
            peak(&block)
        })
        .fold(0.0_f32, f32::max);
    assert!((0.0001..0.1).contains(&wet), "{wet}");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn latency_transition_and_retirement_are_heap_free_in_the_callback() {
    use crate::test_allocations::{CallbackCounts, measure_callback};
    let mut mixer = AudioMixer::mock().unwrap();
    let flat = AudioMixAsset::try_from(AudioMixSource::default()).unwrap();
    let mut source = AudioMixSource::default();
    source
        .master
        .effects
        .push(BusEffectConfig::LookaheadLimiter(
            LookaheadLimiterSettings {
                lookahead_ms: 20.,
                ..Default::default()
            },
        ));
    let delayed = AudioMixAsset::try_from(source).unwrap();
    let mut samples = [0.; 128];
    play(&mut mixer, 48_000, [Frame::from_mono(0.25); 12_000]);
    for mix in [&flat, &delayed, &flat] {
        mixer.apply_mix(mix).unwrap();
        let counts = measure_callback(|| {
            for _ in 0..60 {
                render(&mut mixer, &mut samples);
            }
        });
        assert_eq!(counts, CallbackCounts::default());
        assert!((samples[127] - 0.25).abs() < 1e-5);
    }
}

#[test]
fn first_dag_reclaims_dry_chains_and_advances_render_stamp() {
    first_dag_release(false);
}

#[test]
fn first_dag_timeout_recovers_audible_output_on_late_dry_receipt() {
    first_dag_release(true);
}

fn first_dag_release(delayed: bool) {
    use crate::mixer::plan::{RELEASED, RELEASING};
    use std::sync::atomic::Ordering;
    let mut m = AudioMixer::mock_with_send_pool(crate::SendPoolConfig { capacity: 0 }).unwrap();
    let budget = m.master.effects.budget().clone();
    let initial = budget.used_bytes();
    let delay = BusEffectConfig::Delay {
        delay_seconds: 1.,
        feedback: 0.,
        damping_hz: None,
        mix: 1.,
    };
    for i in 0..5 {
        m.add_bus_with_effects(AudioBusId::new(format!("dry{i}")), &[delay; 8])
            .unwrap();
    }
    m.advance_mock(Duration::from_millis(1));
    let dry = budget.used_bytes() - initial;
    assert!(dry > crate::MAX_MIXER_DSP_MEMORY_BYTES * 9 / 10);
    let stamp = m.render_control().unwrap().stamp(0);
    m.dry.delay_receipt.store(delayed, Ordering::Release);
    let result = m.apply_mix(&AudioMixAsset::try_from(AudioMixSource::default()).unwrap());
    if delayed {
        result.unwrap();
        assert!(m.graph_change_pending());
        let result = m.apply_mix(&AudioMixAsset::try_from(AudioMixSource::default()).unwrap());
        assert!(matches!(result, Err(AudioError::GraphReleaseTimeout)));
        assert_eq!(m.dry.exchange.load(Ordering::Acquire), RELEASING);
        m.sync_dsp().unwrap();
        assert!(m.graph.is_none());
        m.dry.exchange.store(RELEASED, Ordering::Release);
        m.sync_dsp().unwrap();
        assert!(!m.graph_change_pending());
        play(&mut m, 48000, [Frame::from_mono(0.25); 512]);
        let mut pcm = [0.; 256];
        render(&mut m, &mut pcm);
        assert!(pcm.iter().any(|s| s.abs() > 0.01));
    } else {
        result.unwrap();
    }
    assert_eq!(
        m.render_control().unwrap().stamp(0).plan_revision,
        stamp.plan_revision + 1
    );
    m.advance_mock(Duration::from_millis(20));
    m.sync_dsp().unwrap();
    assert_eq!(
        budget.used_bytes(),
        initial + m.graph.as_ref().unwrap().bytes
    );
}

#[test]
fn deferred_dag_edits_preserve_runtime_buses_close_removed_slots_and_recover_rate() {
    use std::sync::atomic::Ordering;
    let mut m = AudioMixer::mock_with_send_pool(crate::SendPoolConfig { capacity: 0 }).unwrap();
    let delay = BusEffectConfig::Delay {
        delay_seconds: 1.,
        feedback: 0.,
        damping_hz: None,
        mix: 1.,
    };
    let mut source = AudioMixSource::default();
    for i in 0..4 {
        source.buses.push(crate::AudioBusDef {
            name: format!("heavy{i}"),
            effects: vec![delay; 8],
            ..Default::default()
        });
    }
    let old = AudioBusId::new("old");
    source.buses.push(crate::AudioBusDef {
        name: old.to_string(),
        ..Default::default()
    });
    m.apply_mix(&AudioMixAsset::try_from(source.clone()).unwrap())
        .unwrap();
    render(&mut m, &mut [0.; 128]);
    m.sync_dsp().unwrap();
    m.dry.delay_receipt.store(true, Ordering::Release);
    for i in 0..3 {
        let id = AudioBusId::new(format!("runtime{i}"));
        match i {
            0 => m.add_bus(id.clone()),
            1 => m.add_bus_with_effects(id.clone(), &[delay]),
            _ => m.create_sub_bus_with_effects(id.clone(), AudioBusId::SFX, &[delay]),
        }
        .unwrap();
        assert!(m.graph_change_pending());
        assert!(!m.buses.contains_key(&id));
        render(&mut m, &mut [0.; 128]);
        m.sync_dsp().unwrap();
        assert!(!m.buses[&id].authored);
        render(&mut m, &mut [0.; 128]);
    }
    let slot = m.buses[&old].index;
    source.buses.last_mut().unwrap().name = "new".into();
    m.apply_mix(&AudioMixAsset::try_from(source).unwrap())
        .unwrap();
    assert!(m.graph_change_pending());
    assert!(matches!(m.sound_bus(&old), Err(AudioError::UnknownBus(_))));
    play(&mut m, 48000, [Frame::from_mono(0.25); 4096]);
    m.backend.mock_renderer().on_change_sample_rate(32000);
    render(&mut m, &mut [0.; 128]);
    m.sync_dsp().unwrap();
    assert!(!m.graph_change_pending());
    assert_eq!(m.buses["new"].index, slot);
    assert!(!m.admission().unwrap().has_voice(slot));
    let mut pcm = [0.; 512];
    render(&mut m, &mut pcm);
    assert!(pcm.iter().any(|x| x.abs() > 0.01));
}
