use std::{collections::BTreeMap, f32::consts::TAU, time::Duration};

use nara_audio::{
    AudioBusDef, AudioBusId, AudioBusMeter, AudioBusSnapshot, AudioClip, AudioError, AudioMixAsset,
    AudioMixSnapshot, AudioMixSource, AudioMixer, AudioSendId, BusDuckingDef, BusEffectConfig,
    BusEffectSnapshot, DistortionKind, EqBandKind, FilterMode, LookaheadLimiterSettings,
    MAX_EFFECTS_PER_BUS, MAX_SEND_TRACKS, PlaybackState, ReverbSendConfig, ReverbSendDef,
    SendPoolConfig,
};

const RATE: u32 = 48_000;
const BLOCK: Duration = Duration::from_millis(1);

fn clip(frames: impl IntoIterator<Item = [f32; 2]>) -> AudioClip {
    let samples: Vec<_> = frames
        .into_iter()
        .flatten()
        .flat_map(f32::to_le_bytes)
        .collect();
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x03\0\x02\0");
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 8).to_le_bytes());
    wav.extend_from_slice(b"\x08\0\x20\0data");
    wav.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    wav.extend_from_slice(&samples);
    AudioClip::from_bytes(wav).unwrap()
}

fn tone(hz: f32, amplitude: f32, ms: u32) -> AudioClip {
    clip((0..RATE * ms / 1000).map(|i| {
        let sample = amplitude * (TAU * i as f32 * hz / RATE as f32).sin();
        [sample; 2]
    }))
}

fn constant(amplitude: f32, ms: usize) -> AudioClip {
    clip(std::iter::repeat_n(
        [amplitude; 2],
        RATE as usize * ms / 1000,
    ))
}

fn impulse(amplitude: f32) -> AudioClip {
    clip(std::iter::once([amplitude; 2]).chain([[0.0; 2]; 47]))
}

fn meter(mixer: &AudioMixer, bus: &AudioBusId) -> AudioBusMeter {
    mixer.meter_snapshot()[bus]
}

fn peak(mixer: &AudioMixer, bus: &AudioBusId) -> f32 {
    meter(mixer, bus).peak_left
}

fn low_pass(cutoff_hz: f32) -> BusEffectConfig {
    BusEffectConfig::Filter {
        mode: FilterMode::LowPass,
        cutoff_hz,
        resonance: 0.0,
        mix: 1.0,
    }
}

#[test]
fn master_and_bus_limit_hot_impulses_and_sines_with_stereo_linking() {
    let settings = LookaheadLimiterSettings {
        ceiling_db: -1.0,
        lookahead_ms: 0.5,
        attack_ms: 50.0,
        ..Default::default()
    };
    let ceiling = 10.0_f32.powf(settings.ceiling_db / 20.0);
    let hot = 10.0_f32.powf(12.0 / 20.0);
    for master in [true, false] {
        let mut mixer = AudioMixer::mock().unwrap();
        let (source, output, input_peak) = if master {
            mixer.set_master_limiter(settings).unwrap();
            mixer.set_bus_volume(&AudioBusId::MASTER, 2.0).unwrap();
            (AudioBusId::SFX, AudioBusId::MASTER, hot / 2.0)
        } else {
            let bus = AudioBusId::new("limited");
            mixer
                .add_bus_with_effects(bus.clone(), &[BusEffectConfig::LookaheadLimiter(settings)])
                .unwrap();
            (bus.clone(), bus, hot)
        };
        let signal = clip((0..960).map(|i| {
            let sample = match i {
                0 => input_peak,
                1..240 => 0.0,
                _ => input_peak * (TAU * i as f32 / 48.0).sin(),
            };
            [sample, -sample * 0.25]
        }));
        mixer.play_one_shot(&signal, &source).unwrap();
        let mut strongest_reduction = 0.0_f32;
        let mut sine_peak = 0.0_f32;
        for ms in 0..25 {
            mixer.advance_mock(BLOCK);
            let sample = meter(&mixer, &output);
            assert!(sample.peak_left <= ceiling + 1e-6, "{sample:?}");
            assert!(
                (sample.peak_right - 0.25 * sample.peak_left).abs() < 1e-6,
                "{sample:?}"
            );
            if ms == 0 {
                assert!(sample.peak_left > 0.5, "{sample:?}");
            }
            if ms >= 5 {
                sine_peak = sine_peak.max(sample.peak_left);
            }
            let handle = if master {
                mixer.master_limiter()
            } else {
                mixer.bus_limiter(&source, 0).unwrap()
            };
            strongest_reduction = strongest_reduction.max(handle.gain_reduction_db());
        }
        assert!((sine_peak - ceiling).abs() < 1e-4, "{sine_peak}");
        assert!(strongest_reduction > 12.0, "{strongest_reduction}");

        if !master {
            mixer
                .set_bus_limiter(
                    &source,
                    0,
                    LookaheadLimiterSettings {
                        ceiling_db: -12.0,
                        ..settings
                    },
                )
                .unwrap();
            mixer.play_one_shot(&constant(2.0, 10), &source).unwrap();
            mixer.advance_mock(Duration::from_millis(5));
            assert!((peak(&mixer, &output) - 10.0_f32.powf(-12.0 / 20.0)).abs() < 1e-6);
        }
    }
}

#[test]
fn limiter_attenuates_before_a_transient_and_releases_on_the_audio_clock() {
    let mut mixer = AudioMixer::mock().unwrap();
    mixer
        .set_master_limiter(LookaheadLimiterSettings {
            ceiling_db: -6.0,
            attack_ms: 4.0,
            ..Default::default()
        })
        .unwrap();
    let sound = clip((0..RATE / 2).map(|i| [if i == 480 { 4.0 } else { 0.25 }; 2]));
    mixer.play_one_shot(&sound, &AudioBusId::SFX).unwrap();

    mixer.advance_mock(Duration::from_millis(9));
    assert!((peak(&mixer, &AudioBusId::MASTER) - 0.25).abs() < 1e-5);
    mixer.advance_mock(Duration::from_millis(4));
    mixer.advance_mock(BLOCK);
    let ahead = peak(&mixer, &AudioBusId::MASTER);
    assert!((0.03..0.13).contains(&ahead), "{ahead}");
    mixer.advance_mock(Duration::from_millis(50));
    let releasing = peak(&mixer, &AudioBusId::MASTER);
    assert!(ahead < releasing && releasing < 0.24, "{releasing}");
    mixer.advance_mock(Duration::from_millis(380));
    assert!((peak(&mixer, &AudioBusId::MASTER) - 0.25).abs() < 0.001);

    mixer
        .set_master_limiter(LookaheadLimiterSettings {
            enabled: false,
            ..mixer.master_limiter().settings().unwrap()
        })
        .unwrap();
    mixer
        .play_one_shot(&impulse(4.0), &AudioBusId::SFX)
        .unwrap();
    mixer.advance_mock(Duration::from_millis(5));
    mixer.advance_mock(BLOCK);
    assert!(peak(&mixer, &AudioBusId::MASTER) > 4.0);
    assert_eq!(mixer.master_limiter().gain_reduction_db(), 0.0);
}

#[test]
fn low_pass_attenuates_highs_and_cutoff_can_change_on_a_live_bus() {
    let mut mixer = AudioMixer::mock().unwrap();
    let id = AudioBusId::new("filtered");
    mixer
        .add_bus_with_effects(id.clone(), &[low_pass(700.0)])
        .unwrap();
    mixer.play_one_shot(&tone(80.0, 0.4, 80), &id).unwrap();
    mixer.advance_mock(Duration::from_millis(40));
    let low_tone = (0..13)
        .map(|_| {
            mixer.advance_mock(BLOCK);
            peak(&mixer, &id)
        })
        .fold(0.0_f32, f32::max);
    assert!(low_tone > 0.36, "{low_tone}");

    mixer.advance_mock(Duration::from_millis(40));
    mixer.play_one_shot(&tone(8000.0, 0.4, 300), &id).unwrap();
    mixer.advance_mock(Duration::from_millis(60));
    let low_cutoff = peak(&mixer, &id);
    assert!(low_cutoff < 0.02, "{low_cutoff}");
    mixer
        .set_filter_cutoff(&id, 0, 14_000.0, Duration::from_millis(80))
        .unwrap();
    mixer.advance_mock(Duration::from_millis(40));
    let moving = peak(&mixer, &id);
    mixer.advance_mock(Duration::from_millis(70));
    let high_cutoff = peak(&mixer, &id);
    assert!(
        low_cutoff < moving && moving < high_cutoff && high_cutoff > 0.25,
        "{low_cutoff}, {moving}, {high_cutoff}"
    );
}

#[test]
fn compressor_reduces_loud_peaks_and_mix_tweens_to_dry() {
    let mut mixer = AudioMixer::mock().unwrap();
    let id = AudioBusId::new("compressed");
    mixer
        .add_bus_with_effects(
            id.clone(),
            &[BusEffectConfig::Compressor {
                threshold_db: -20.0,
                ratio: 8.0,
                attack_ms: 1.0,
                release_ms: 80.0,
                makeup_gain_db: 0.0,
                mix: 1.0,
            }],
        )
        .unwrap();
    mixer.play_one_shot(&constant(0.9, 250), &id).unwrap();
    mixer.advance_mock(Duration::from_millis(30));
    let compressed = peak(&mixer, &id);
    assert!((0.1..0.16).contains(&compressed), "{compressed}");
    mixer
        .set_bus_effect_mix(&id, 0, 0.0, Duration::from_millis(80))
        .unwrap();
    mixer.advance_mock(Duration::from_millis(40));
    let moving = peak(&mixer, &id);
    assert!((0.5..0.8).contains(&moving), "{moving}");
    mixer.advance_mock(Duration::from_millis(70));
    assert!((peak(&mixer, &id) - 0.9).abs() < 1e-6);
}

#[test]
fn invalid_inserts_are_rejected_without_consuming_a_bus() {
    let mut mixer = AudioMixer::mock().unwrap();
    let id = AudioBusId::new("test");
    let invalid = [
        low_pass(f32::NAN),
        BusEffectConfig::EqBand {
            kind: EqBandKind::Bell,
            frequency_hz: 500.0,
            gain_db: 3.0,
            q: 0.0,
        },
        BusEffectConfig::Compressor {
            threshold_db: -12.0,
            ratio: f32::INFINITY,
            attack_ms: 2.0,
            release_ms: 50.0,
            makeup_gain_db: 0.0,
            mix: 1.0,
        },
        BusEffectConfig::Delay {
            delay_seconds: 0.0,
            feedback: 0.5,
            damping_hz: None,
            mix: 1.0,
        },
        BusEffectConfig::Distortion {
            kind: DistortionKind::SoftClip,
            drive_db: -65.0,
            mix: 1.0,
        },
        BusEffectConfig::Reverb {
            feedback: 1.0,
            damping: 0.2,
            stereo_width: 1.0,
            mix: 1.0,
        },
        BusEffectConfig::LookaheadLimiter(LookaheadLimiterSettings {
            ceiling_db: 0.1,
            ..Default::default()
        }),
    ];
    for effect in invalid {
        assert!(
            matches!(
                mixer.add_bus_with_effects(id.clone(), &[effect]),
                Err(AudioError::InvalidDspEffect(_))
            ),
            "{effect:?}"
        );
        assert!(mixer.bus(&id).is_none());
    }
    assert!(matches!(
        mixer.add_bus_with_effects(id.clone(), &[low_pass(800.0); MAX_EFFECTS_PER_BUS + 1]),
        Err(AudioError::EffectCapacity)
    ));
    mixer.add_bus(id.clone()).unwrap();
    assert!(matches!(
        mixer.set_bus_effect_mix(&id, 0, 1.0, BLOCK),
        Err(AudioError::UnknownBusEffect { .. })
    ));
}

fn render_wet_tail(mixer: &mut AudioMixer, bus: &AudioBusId) -> f32 {
    mixer.play_one_shot(&impulse(0.5), bus).unwrap();
    mixer.advance_mock(BLOCK);
    assert!(
        (peak(mixer, &AudioBusId::MASTER) - 0.5 * mixer.bus_settings(bus).unwrap().volume).abs()
            < 1e-5
    );
    let mut wet = 0.0_f32;
    for _ in 1..80 {
        mixer.advance_mock(BLOCK);
        assert_eq!(meter(mixer, bus), AudioBusMeter::default());
        wet = wet.max(peak(mixer, &AudioBusId::MASTER));
    }
    wet
}

#[test]
fn send_tracks_render_a_wet_tail_and_ramp_on_existing_nested_buses() {
    let tail_at = |elapsed: Duration| {
        let mut mixer = AudioMixer::mock().unwrap();
        let bus = AudioBusId::new("footsteps");
        mixer.create_sub_bus(bus.clone(), AudioBusId::SFX).unwrap();
        let room = AudioSendId::new("room");
        mixer
            .add_reverb_send(room.clone(), ReverbSendConfig::default())
            .unwrap();
        if !elapsed.is_zero() {
            mixer
                .set_bus_send_level(&bus, &room, 0.6, Duration::from_millis(500))
                .unwrap();
            mixer.advance_mock(elapsed);
        }
        render_wet_tail(&mut mixer, &bus)
    };
    let off = tail_at(Duration::ZERO);
    let half = tail_at(Duration::from_millis(250));
    let full = tail_at(Duration::from_millis(510));
    assert_eq!(off, 0.0);
    assert!(half > 0.0001 && full > half * 5.0, "{half}, {full}");
}

#[test]
fn send_pool_caps_and_validates_slot_assignments() {
    let mut mixer = AudioMixer::mock().unwrap();
    let config = ReverbSendConfig::default();
    assert!(matches!(
        mixer.add_reverb_send(AudioSendId::new(" "), config),
        Err(AudioError::EmptySendName)
    ));
    assert!(matches!(
        mixer.add_reverb_send(
            AudioSendId::new("bad"),
            ReverbSendConfig {
                damping: f32::NAN,
                ..config
            }
        ),
        Err(AudioError::InvalidDspEffect(_))
    ));
    for i in 0..MAX_SEND_TRACKS {
        mixer
            .add_reverb_send(AudioSendId::new(format!("send-{i}")), config)
            .unwrap();
    }
    let send = AudioSendId::new("send-0");
    assert!(matches!(
        mixer.add_reverb_send(send.clone(), config),
        Err(AudioError::DuplicateSend(_))
    ));
    assert!(matches!(
        mixer.add_reverb_send(AudioSendId::new("extra"), config),
        Err(AudioError::SendTrackCapacity)
    ));
    assert!(matches!(
        mixer.set_bus_send_level(&AudioBusId::SFX, &send, 2.1, BLOCK),
        Err(AudioError::InvalidDspEffect(_))
    ));
    assert!(matches!(
        mixer.set_bus_send_level(&AudioBusId::MASTER, &send, 0.1, BLOCK),
        Err(AudioError::MasterIsOutputOnly)
    ));
    assert!(matches!(
        AudioMixer::mock_with_send_pool(SendPoolConfig {
            capacity: MAX_SEND_TRACKS + 1
        }),
        Err(AudioError::SendTrackCapacity)
    ));
}

fn snapshot_mix() -> AudioMixAsset {
    let source = AudioMixSource {
        reverb_sends: vec![ReverbSendDef {
            name: "cave".into(),
            config: ReverbSendConfig::default(),
        }],
        buses: vec![AudioBusDef {
            parent: "master".into(),
            voice_limit: None,
            name: "sfx".into(),
            volume: 1.0,
            effects: vec![low_pass(700.0)],
            send_levels: BTreeMap::new(),
            ducking: None,
        }],
        snapshots: BTreeMap::from([
            (
                "indoors".into(),
                AudioMixSnapshot {
                    buses: BTreeMap::from([
                        (
                            "sfx".into(),
                            AudioBusSnapshot {
                                volume: Some(0.5),
                                effects: BTreeMap::from([(
                                    0,
                                    BusEffectSnapshot {
                                        cutoff_hz: None,
                                        mix: Some(1.0),
                                        bypassed: Some(true),
                                    },
                                )]),
                                ..Default::default()
                            },
                        ),
                        (
                            "bgm".into(),
                            AudioBusSnapshot {
                                muted: Some(true),
                                ..Default::default()
                            },
                        ),
                    ]),
                    ..Default::default()
                },
            ),
            (
                "wet".into(),
                AudioMixSnapshot {
                    buses: BTreeMap::from([(
                        "voice".into(),
                        AudioBusSnapshot {
                            send_levels: BTreeMap::from([("cave".into(), 0.6)]),
                            ..Default::default()
                        },
                    )]),
                    ..Default::default()
                },
            ),
        ]),
        ..Default::default()
    };
    let original: AudioMixAsset = source.try_into().unwrap();
    AudioMixAsset::from_cooked(&original.encode_cooked().unwrap()).unwrap()
}

#[test]
fn snapshots_tween_mutes_volumes_and_effect_bypass_without_restarting_voices() {
    let mix = snapshot_mix();
    let mut mixer = AudioMixer::mock().unwrap();
    let dry = constant(0.5, 1000);
    let sfx = mixer
        .play_one_shot(&tone(8000.0, 0.4, 1000), &AudioBusId::SFX)
        .unwrap();
    mixer.play_one_shot(&dry, &AudioBusId::BGM).unwrap();
    mixer.apply_mix(&mix).unwrap();
    mixer.advance_mock(Duration::from_millis(60));
    let before = peak(&mixer, &AudioBusId::SFX);
    assert!(before < 0.02, "{before}");
    assert!((peak(&mixer, &AudioBusId::BGM) - 0.5).abs() < 1e-5);

    mixer
        .transition_to_snapshot(&mix, "indoors", Duration::from_millis(100))
        .unwrap();
    mixer.advance_mock(Duration::from_millis(50));
    let sfx_middle = peak(&mixer, &AudioBusId::SFX);
    let bgm_middle = peak(&mixer, &AudioBusId::BGM);
    assert!(before < sfx_middle && sfx_middle < 0.23, "{sfx_middle}");
    assert!(
        (0.0..0.5).contains(&bgm_middle) && bgm_middle > 0.0,
        "{bgm_middle}"
    );
    mixer.advance_mock(Duration::from_millis(70));
    assert_eq!(sfx.state(), PlaybackState::Playing);
    assert!((peak(&mixer, &AudioBusId::SFX) - 0.4 * 0.5 * (TAU / 3.0).sin()).abs() < 1e-4);
    assert_eq!(peak(&mixer, &AudioBusId::BGM), 0.0);
}

#[test]
fn snapshots_transition_send_levels_and_check_capacity_before_installing() {
    let mix = snapshot_mix();
    let mut mixer = AudioMixer::mock_with_send_pool(SendPoolConfig { capacity: 0 }).unwrap();
    assert!(matches!(
        mixer.apply_mix(&mix),
        Err(AudioError::SendTrackCapacity)
    ));
    assert!(matches!(
        mixer.set_filter_cutoff(&AudioBusId::SFX, 0, 1000.0, BLOCK),
        Err(AudioError::UnknownBusEffect { .. })
    ));
    assert!(matches!(
        mixer.transition_to_snapshot(&mix, "indoors", BLOCK),
        Err(AudioError::UnknownBusEffect { .. })
    ));
    assert!(!mixer.bus_settings(&AudioBusId::BGM).unwrap().muted);

    let tail_at = |elapsed: Duration| {
        let mut mixer = AudioMixer::mock().unwrap();
        mixer.apply_mix(&mix).unwrap();
        if !elapsed.is_zero() {
            mixer
                .transition_to_snapshot(&mix, "wet", Duration::from_millis(200))
                .unwrap();
            mixer.advance_mock(elapsed);
        }
        render_wet_tail(&mut mixer, &AudioBusId::VOICE)
    };
    let initial = tail_at(Duration::ZERO);
    let middle = tail_at(Duration::from_millis(100));
    let final_peak = tail_at(Duration::from_millis(210));
    assert_eq!(initial, 0.0);
    assert!(
        middle > 0.0001 && final_peak > 5.0 * middle,
        "{middle}, {final_peak}"
    );
}

#[test]
fn applied_mix_installs_the_master_chain_limiter_and_authored_ducking() {
    let mix = AudioMixAsset::try_from(AudioMixSource {
        master: nara_audio::MasterDef {
            volume: 1.5,
            profile: Some(nara_audio::MasteringProfile::Custom(
                LookaheadLimiterSettings {
                    ceiling_db: -6.0,
                    ..Default::default()
                },
            )),
            effects: vec![BusEffectConfig::Distortion {
                kind: DistortionKind::HardClip,
                drive_db: 6.0,
                mix: 1.0,
            }],
        },
        buses: vec![AudioBusDef {
            parent: "master".into(),
            voice_limit: None,
            name: "score".into(),
            volume: 1.0,
            effects: Vec::new(),
            send_levels: BTreeMap::new(),
            ducking: Some(BusDuckingDef {
                trigger: "voice".into(),
                threshold: 0.1,
                duck_gain: 0.25,
                attack_ms: 5.0,
                release_ms: 20.0,
            }),
        }],
        snapshots: BTreeMap::from([(
            "bypass".into(),
            AudioMixSnapshot {
                master_limiter_enabled: Some(false),
                ..Default::default()
            },
        )]),
        ..Default::default()
    })
    .unwrap();
    let mut mixer = AudioMixer::mock().unwrap();
    mixer.apply_mix(&mix).unwrap();
    let score = AudioBusId::new("score");
    mixer.play_one_shot(&constant(0.8, 500), &score).unwrap();
    mixer.advance_mock(Duration::from_millis(20));
    let ceiling = 10.0_f32.powf(-6.0 / 20.0);
    assert!((peak(&mixer, &AudioBusId::MASTER) - ceiling).abs() < 1e-5);
    assert!(mixer.master_limiter().gain_reduction_db() > 3.0);

    mixer
        .transition_to_snapshot(&mix, "bypass", Duration::from_millis(50))
        .unwrap();
    mixer.advance_mock(Duration::from_millis(25));
    assert!((0.55..0.7).contains(&peak(&mixer, &AudioBusId::MASTER)));
    mixer.advance_mock(Duration::from_millis(30));
    assert!((peak(&mixer, &AudioBusId::MASTER) - ceiling * 1.5).abs() < 1e-5);
    assert_eq!(mixer.master_limiter().gain_reduction_db(), 0.0);

    mixer
        .play_one_shot(&constant(0.2, 50), &AudioBusId::VOICE)
        .unwrap();
    mixer.advance_mock(Duration::from_millis(20));
    assert!((peak(&mixer, &score) - 0.2).abs() < 1e-5);
    mixer.advance_mock(Duration::from_millis(90));
    assert!((peak(&mixer, &score) - 0.8).abs() < 1e-5);
}

fn long_delay() -> BusEffectConfig {
    BusEffectConfig::Delay {
        delay_seconds: 2.0,
        feedback: 0.4,
        damping_hz: Some(9_000.0),
        mix: 1.0,
    }
}

#[test]
fn over_budget_mix_fails_before_replacing_live_sends_or_adding_buses() {
    let mut mixer = AudioMixer::mock_with_send_pool(SendPoolConfig { capacity: 1 }).unwrap();
    let room = AudioSendId::new("room");
    mixer
        .add_reverb_send(room.clone(), ReverbSendConfig::default())
        .unwrap();
    mixer
        .set_bus_send_level(&AudioBusId::SFX, &room, 1.0, Duration::ZERO)
        .unwrap();
    mixer.advance_mock(BLOCK);

    let buses = (0..125)
        .map(|i| AudioBusDef {
            parent: "master".into(),
            voice_limit: None,
            name: format!("delay-{i}"),
            volume: 1.0,
            effects: vec![long_delay(); MAX_EFFECTS_PER_BUS],
            send_levels: BTreeMap::new(),
            ducking: None,
        })
        .collect();
    let mut source = AudioMixSource {
        master: nara_audio::MasterDef {
            volume: 0.5,
            ..Default::default()
        },
        buses,
        reverb_sends: vec![ReverbSendDef {
            name: "cave".into(),
            config: ReverbSendConfig::default(),
        }],
        ..Default::default()
    };
    let mix = AudioMixAsset::try_from(source.clone());
    let Err(nara_audio::AudioMixError::DspBudgetExceeded {
        required: requested_bytes,
        available: limit_bytes,
    }) = mix
    else {
        panic!("excessive mix must fail budget preflight");
    };
    assert_eq!(limit_bytes, nara_audio::MAX_MIXER_DSP_MEMORY_BYTES);
    assert!(requested_bytes > 700 * 1024 * 1024);
    // A smaller document fits at the reference rate but not on this device.
    source.buses.truncate(3);
    let mix = AudioMixAsset::try_from(source).unwrap();
    assert!(mixer.set_mock_sample_rate(96_000));
    assert!(matches!(
        mixer.apply_mix(&mix),
        Err(AudioError::DspMemoryBudgetExceeded { .. })
    ));
    assert!(mixer.bus(&AudioBusId::new("delay-0")).is_none());
    assert!(mixer.set_mock_sample_rate(48_000));
    assert_eq!(mixer.bus_settings(&AudioBusId::MASTER).unwrap().volume, 1.0);
    assert!(render_wet_tail(&mut mixer, &AudioBusId::SFX) > 0.001);
}

#[test]
fn dsp_budget_counts_both_live_and_pending_bus_chains() {
    let mut mixer = AudioMixer::mock_with_send_pool(SendPoolConfig { capacity: 0 }).unwrap();
    let chain = [long_delay(); MAX_EFFECTS_PER_BUS];
    for i in 0..3 {
        mixer
            .add_bus_with_effects(AudioBusId::new(format!("live-{i}")), &chain)
            .unwrap();
    }
    mixer.advance_mock(BLOCK);
    for i in 0..2 {
        mixer
            .create_sub_bus_with_effects(
                AudioBusId::new(format!("pending-{i}")),
                AudioBusId::SFX,
                &chain,
            )
            .unwrap();
    }
    let rejected = AudioBusId::new("over-budget");
    assert!(matches!(
        mixer.add_bus_with_effects(rejected.clone(), &chain),
        Err(AudioError::DspMemoryBudgetExceeded { .. })
    ));
    assert!(mixer.bus(&rejected).is_none());
}

fn wet_after_first_block(mixer: &mut AudioMixer) -> f32 {
    (1..80)
        .map(|_| {
            mixer.advance_mock(BLOCK);
            peak(mixer, &AudioBusId::MASTER)
        })
        .fold(0.0_f32, f32::max)
}

#[test]
fn muting_an_ancestor_blocks_new_child_sends_and_leaves_the_tail() {
    let mut mixer = AudioMixer::mock().unwrap();
    let bus = AudioBusId::new("footsteps");
    mixer.create_sub_bus(bus.clone(), AudioBusId::SFX).unwrap();
    let room = AudioSendId::new("room");
    mixer
        .add_reverb_send(room.clone(), ReverbSendConfig::default())
        .unwrap();
    mixer
        .set_bus_send_level(&bus, &room, 1.0, Duration::ZERO)
        .unwrap();

    mixer.set_bus_muted(&AudioBusId::SFX, true).unwrap();
    mixer.play_one_shot(&impulse(0.5), &bus).unwrap();
    mixer.advance_mock(BLOCK);
    assert_eq!(peak(&mixer, &AudioBusId::MASTER), 0.0);
    assert_eq!(wet_after_first_block(&mut mixer), 0.0);

    mixer.set_bus_muted(&AudioBusId::SFX, false).unwrap();
    mixer.play_one_shot(&impulse(0.5), &bus).unwrap();
    mixer.advance_mock(BLOCK);
    assert_eq!(peak(&mixer, &AudioBusId::MASTER), 0.5);
    mixer.set_bus_muted(&AudioBusId::SFX, true).unwrap();
    assert!(wet_after_first_block(&mut mixer) > 0.001);
}

#[test]
fn nested_send_follows_all_ancestor_faders_and_ducking() {
    let wet = |parent_gain, duck_gain| {
        let mut mixer = AudioMixer::mock().unwrap();
        let parent = AudioBusId::new("movement");
        let child = AudioBusId::new("footsteps");
        let trigger = AudioBusId::new("sidechain");
        let room = AudioSendId::new("room");
        mixer
            .create_sub_bus(parent.clone(), AudioBusId::SFX)
            .unwrap();
        mixer.create_sub_bus(child.clone(), &parent).unwrap();
        mixer
            .create_sub_bus(trigger.clone(), AudioBusId::BGM)
            .unwrap();
        mixer.set_bus_muted(&AudioBusId::BGM, true).unwrap();
        mixer
            .add_reverb_send(room.clone(), ReverbSendConfig::default())
            .unwrap();
        mixer
            .set_bus_send_level(&child, &room, 1.0, Duration::ZERO)
            .unwrap();
        mixer.set_bus_volume(&parent, parent_gain).unwrap();
        mixer
            .set_bus_ducking(
                &AudioBusId::SFX,
                nara_audio::BusDucking {
                    trigger: trigger.clone(),
                    threshold: 0.1,
                    duck_gain,
                    attack: Duration::ZERO,
                    release: Duration::ZERO,
                },
            )
            .unwrap();
        mixer.play_one_shot(&constant(0.5, 100), &trigger).unwrap();
        mixer.advance_mock(Duration::from_millis(5));
        mixer.play_one_shot(&impulse(0.5), &child).unwrap();
        mixer.advance_mock(BLOCK);
        wet_after_first_block(&mut mixer)
    };
    let full = wet(1.0, 1.0);
    let attenuated = wet(0.5, 0.25);
    assert!(full > 0.001);
    assert!(
        (attenuated / full - 0.125).abs() < 1e-5,
        "{attenuated}, {full}"
    );
}

#[test]
fn capacity_one_mix_reclaims_a_send_without_carrying_routes_or_tail() {
    let mut mixer = AudioMixer::mock_with_send_pool(SendPoolConfig { capacity: 1 }).unwrap();
    let mix = |name: &str| {
        AudioMixAsset::try_from(AudioMixSource {
            reverb_sends: vec![ReverbSendDef {
                name: name.into(),
                config: ReverbSendConfig::default(),
            }],
            ..Default::default()
        })
        .unwrap()
    };
    let room = AudioSendId::new("room");
    let cave = AudioSendId::new("cave");
    mixer.apply_mix(&mix(room.as_str())).unwrap();
    // SFX is omitted in both mix assets, so this route must be cleared by slot reclamation.
    mixer
        .set_bus_send_level(&AudioBusId::SFX, &room, 1.0, Duration::ZERO)
        .unwrap();
    mixer
        .play_one_shot(&impulse(0.5), &AudioBusId::SFX)
        .unwrap();
    mixer.advance_mock(BLOCK);

    mixer.apply_mix(&mix(cave.as_str())).unwrap();
    assert!(matches!(
        mixer.set_bus_send_level(&AudioBusId::SFX, &room, 1.0, BLOCK),
        Err(AudioError::UnknownSend(_))
    ));
    assert_eq!(render_wet_tail(&mut mixer, &AudioBusId::SFX), 0.0);
    mixer
        .set_bus_send_level(&AudioBusId::SFX, &cave, 1.0, Duration::ZERO)
        .unwrap();
    assert!(render_wet_tail(&mut mixer, &AudioBusId::SFX) > 0.001);

    mixer.remove_reverb_send(&cave).unwrap();
    assert!(matches!(
        mixer.remove_reverb_send(&cave),
        Err(AudioError::UnknownSend(_))
    ));
    mixer
        .add_reverb_send(room, ReverbSendConfig::default())
        .unwrap();
    assert_eq!(render_wet_tail(&mut mixer, &AudioBusId::SFX), 0.0);
}

#[test]
fn reapplying_a_mix_keeps_live_limiter_history_and_updates_matching_inserts() {
    let limiter = BusEffectConfig::LookaheadLimiter(LookaheadLimiterSettings {
        lookahead_ms: 20.0,
        ..Default::default()
    });
    let source = AudioMixSource {
        master: nara_audio::MasterDef {
            effects: vec![limiter],
            ..Default::default()
        },
        buses: vec![AudioBusDef {
            parent: "master".into(),
            voice_limit: None,
            name: "sfx".into(),
            volume: 1.0,
            effects: vec![limiter],
            send_levels: BTreeMap::new(),
            ducking: None,
        }],
        ..Default::default()
    };
    let mix = AudioMixAsset::try_from(source.clone()).unwrap();
    let mut mixer = AudioMixer::mock().unwrap();
    mixer.apply_mix(&mix).unwrap();
    mixer
        .play_one_shot(&constant(0.75, 200), &AudioBusId::SFX)
        .unwrap();
    mixer.advance_mock(Duration::from_millis(55));
    assert_eq!(peak(&mixer, &AudioBusId::MASTER), 0.75);
    mixer.apply_mix(&mix).unwrap();
    for _ in 0..1_440 {
        mixer.advance_mock(Duration::from_nanos(20_834));
        assert_eq!(peak(&mixer, &AudioBusId::MASTER), 0.75);
    }

    let changed = AudioMixAsset::try_from(AudioMixSource {
        master: nara_audio::MasterDef {
            effects: vec![BusEffectConfig::LookaheadLimiter(
                LookaheadLimiterSettings {
                    ceiling_db: -6.0,
                    lookahead_ms: 20.0,
                    ..Default::default()
                },
            )],
            ..Default::default()
        },
        ..source
    })
    .unwrap();
    mixer.apply_mix(&changed).unwrap();
    for _ in 0..20 {
        mixer.advance_mock(BLOCK);
        assert!(peak(&mixer, &AudioBusId::MASTER) > 0.49);
    }
    assert!((peak(&mixer, &AudioBusId::MASTER) - 10.0_f32.powf(-6.0 / 20.0)).abs() < 1e-6);
}

#[test]
fn snapshot_rejects_an_installed_effect_of_the_wrong_kind_before_mutating() {
    let original = snapshot_mix();
    let mut changed = original.source().clone();
    changed.snapshots.clear();
    changed.buses[0].effects[0] = BusEffectConfig::Compressor {
        threshold_db: -20.0,
        ratio: 8.0,
        attack_ms: 0.1,
        release_ms: 80.0,
        makeup_gain_db: 0.0,
        mix: 1.0,
    };
    let mut mixer = AudioMixer::mock().unwrap();
    mixer
        .apply_mix(&AudioMixAsset::try_from(changed).unwrap())
        .unwrap();
    assert!(matches!(
        mixer.transition_to_snapshot(&original, "indoors", Duration::ZERO),
        Err(AudioError::BusEffectLayoutMismatch { bus, index: 0 }) if bus == AudioBusId::SFX
    ));
    assert_eq!(mixer.bus_settings(&AudioBusId::SFX).unwrap().volume, 1.0);
    assert!(!mixer.bus_settings(&AudioBusId::BGM).unwrap().muted);
    mixer
        .play_one_shot(&constant(0.9, 30), &AudioBusId::SFX)
        .unwrap();
    mixer.advance_mock(Duration::from_millis(15));
    assert!((0.1..0.16).contains(&peak(&mixer, &AudioBusId::SFX)));
}
