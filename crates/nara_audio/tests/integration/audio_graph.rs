use nara_audio::*;
use std::time::Duration;
fn bus(name: &str, parent: &str) -> AudioBusDef {
    AudioBusDef {
        name: name.into(),
        parent: parent.into(),
        ..Default::default()
    }
}
fn aux(name: &str, output: &str) -> AudioAuxDef {
    AudioAuxDef {
        name: name.into(),
        output: output.into(),
        volume: 1.,
        effects: vec![],
    }
}
fn duck(detector: &str, target: &str, db: f32) -> SidechainDef {
    SidechainDef {
        detector: detector.into(),
        target: target.into(),
        threshold_db: -20.,
        reduction_db: db,
        attack_ms: 0.,
        release_ms: 0.,
    }
}
fn send(target: &str, tap: SendTapPoint) -> AudioSendDef {
    AudioSendDef {
        source: "sfx".into(),
        target_aux: target.into(),
        tap,
        gain: 1.,
    }
}
fn clip(level: f32) -> AudioClip {
    AudioClip::from_mono_f32(48000, &vec![level; 48000]).unwrap()
}
fn limit() -> BusEffectConfig {
    BusEffectConfig::LookaheadLimiter(LookaheadLimiterSettings {
        lookahead_ms: 20.,
        ..Default::default()
    })
}
#[test]
fn exact_closed_cycle_paths_exclude_unrelated_and_downstream_edges() {
    for (buses, auxes, sidechains, kinds) in [
        (
            vec![bus("a", "b"), bus("b", "a")],
            vec![],
            vec![],
            [GraphEdgeKind::Dry, GraphEdgeKind::Dry],
        ),
        (
            vec![],
            vec![aux("a", "b"), aux("b", "a")],
            vec![],
            [GraphEdgeKind::Return, GraphEdgeKind::Return],
        ),
        (
            vec![bus("a", "master"), bus("b", "master")],
            vec![],
            vec![duck("a", "b", 1.), duck("b", "a", 1.)],
            [GraphEdgeKind::Sidechain, GraphEdgeKind::Sidechain],
        ),
        (
            vec![bus("a", "b"), bus("b", "master")],
            vec![],
            vec![duck("b", "a", 1.)],
            [GraphEdgeKind::Dry, GraphEdgeKind::Sidechain],
        ),
    ] {
        let s = AudioMixSource {
            buses,
            auxes,
            sidechains,
            ..Default::default()
        };
        let Err(AudioGraphError::Cycle { path }) = AudioMixGraph::compile(&s) else {
            panic!()
        };
        assert_eq!(path.len(), 2);
        for (i, (a, b)) in [("a", "b"), ("b", "a")].into_iter().enumerate() {
            assert_eq!(
                path[i],
                GraphEdgeDescription {
                    source: a.into(),
                    target: b.into(),
                    kind: kinds[i]
                }
            );
        }
    }
}
#[test]
fn deterministic_nested_faders_and_chained_returns() {
    let mut s = AudioMixSource {
        buses: vec![bus("sfx", "parent"), bus("parent", "master")],
        auxes: vec![aux("a", "b"), aux("b", "master")],
        sends: vec![
            send("a", SendTapPoint::PreFader),
            send("b", SendTapPoint::PostFader),
            send("b", SendTapPoint::PostPathGain),
        ],
        ..Default::default()
    };
    for b in &mut s.buses {
        b.volume = 0.5;
    }
    let asset = AudioMixAsset::try_from(s.clone()).unwrap();
    let bytes = asset.encode_cooked().unwrap();
    s.buses.reverse();
    s.auxes.reverse();
    s.sends.reverse();
    assert_eq!(
        bytes,
        AudioMixAsset::try_from(s).unwrap().encode_cooked().unwrap()
    );
    assert_eq!(asset, AudioMixAsset::from_cooked(&bytes).unwrap());
    let mut m = AudioMixer::mock().unwrap();
    m.apply_mix(&asset).unwrap();
    m.play_one_shot(&clip(0.25), &AudioBusId::SFX).unwrap();
    m.advance_mock(Duration::from_millis(2));
    let levels = m.meter_snapshot();
    assert!(
        (levels[&AudioBusId::MASTER].peak_left - 0.5).abs() < 1e-5,
        "{levels:?}"
    );
    assert!((levels[&AudioBusId::new("b")].peak_right - 0.4375).abs() < 1e-5);
    let generation = m.graph_generation();
    m.apply_mix(&AudioMixAsset::try_from(AudioMixSource::default()).unwrap())
        .unwrap();
    assert!(m.graph_generation() > generation);
    assert!(m.bus_settings(&AudioBusId::new("a")).is_none());
}
#[test]
fn manual_ducking_compiles_reverse_order_detectors_and_rejects_cycles() {
    let mut mixer = AudioMixer::mock().unwrap();
    let rule = |trigger| BusDucking {
        trigger,
        attack: Duration::ZERO,
        duck_gain: 0.25,
        ..Default::default()
    };
    mixer
        .set_bus_ducking(&AudioBusId::VOICE, rule(AudioBusId::SFX))
        .unwrap();
    let generation = mixer.graph_generation();
    assert!(
        mixer
            .set_bus_ducking(&AudioBusId::SFX, rule(AudioBusId::VOICE))
            .is_err()
    );
    assert_eq!(mixer.graph_generation(), generation);
    mixer.play_one_shot(&clip(0.4), &AudioBusId::SFX).unwrap();
    mixer.play_one_shot(&clip(0.4), &AudioBusId::VOICE).unwrap();
    mixer.advance_mock(Duration::from_millis(1));
    assert!((mixer.meter_snapshot()[&AudioBusId::VOICE].peak_left - 0.1).abs() < 1e-6);
}
#[test]
fn post_path_send_inherits_the_ancestor_duck_envelope_in_the_same_block() {
    let asset = AudioMixAsset::try_from(AudioMixSource {
        buses: vec![bus("sfx", "parent"), bus("parent", "master")],
        auxes: vec![aux("room", "master")],
        sends: vec![send("room", SendTapPoint::PostPathGain)],
        sidechains: vec![duck("voice", "parent", 12.)],
        ..Default::default()
    })
    .unwrap();
    let mut mixer = AudioMixer::mock().unwrap();
    mixer.apply_mix(&asset).unwrap();
    mixer.play_one_shot(&clip(0.5), &AudioBusId::SFX).unwrap();
    mixer.play_one_shot(&clip(0.3), &AudioBusId::VOICE).unwrap();
    mixer.advance_mock(Duration::from_millis(1));
    let expected = 0.5 * 10f32.powf(-12. / 20.);
    for bus in ["parent", "room"] {
        assert!((mixer.meter_snapshot()[&AudioBusId::new(bus)].peak_left - expected).abs() < 1e-5);
    }
}
#[test]
fn same_block_stereo_linked_minimum_gain_and_aligned_detector() {
    for delayed in [false, true] {
        let mut voice = bus("voice", "master");
        if delayed {
            voice.effects.push(limit());
        }
        let asset = AudioMixAsset::try_from(AudioMixSource {
            buses: vec![voice],
            sidechains: vec![duck("voice", "sfx", 12.), duck("bgm", "sfx", 6.)],
            ..Default::default()
        })
        .unwrap();
        let mut m = AudioMixer::mock().unwrap();
        m.apply_mix(&asset).unwrap();
        let right = AudioClip::from_stereo_f32(48000, &[[0., 0.3]; 2048]).unwrap();
        m.play_one_shot(&right, &AudioBusId::VOICE).unwrap();
        m.play_one_shot(&clip(0.4), &AudioBusId::SFX).unwrap();
        m.play_one_shot(&clip(0.2), &AudioBusId::BGM).unwrap();
        if delayed {
            m.advance_mock(Duration::from_millis(20));
            assert_eq!(m.meter_snapshot()[&AudioBusId::SFX].peak_left, 0.);
        }
        m.advance_mock(Duration::from_millis(1));
        let level = m.meter_snapshot()[&AudioBusId::SFX];
        let gain = 10f32.powf(-12. / 20.);
        assert_eq!(m.sidechain_gain("sfx"), Some(gain));
        let id = m.sidechain_target_id("voice", "sfx").unwrap();
        let Some(AudioWhyDecision::SidechainActive {
            detector_db,
            threshold_db,
            gain_reduction_db,
            ..
        }) = m.causal_why(id)
        else {
            panic!("missing active detector")
        };
        assert!(detector_db > threshold_db);
        assert!((gain_reduction_db - 12.).abs() < 1e-4);
        assert!((level.peak_left - 0.4 * gain).abs() < 1e-5);
        assert_eq!(level.peak_left, level.peak_right);
    }
}
#[test]
fn changing_latency_never_doubles_transport_or_opens_a_silent_gap() {
    let flat = AudioMixAsset::try_from(AudioMixSource::default()).unwrap();
    let mut s = AudioMixSource::default();
    let mut b = bus("sfx", "master");
    b.effects.push(limit());
    s.buses.push(b);
    let delayed = AudioMixAsset::try_from(s).unwrap();
    let mut m = AudioMixer::mock().unwrap();
    m.apply_mix(&flat).unwrap();
    let shot = m.play_one_shot(&clip(0.4), &AudioBusId::SFX).unwrap();
    m.advance_mock(Duration::from_millis(30));
    for asset in [&delayed, &flat] {
        let start = shot.position();
        m.apply_mix(asset).unwrap();
        for _ in 0..80 {
            m.advance_mock(Duration::from_millis(1));
            assert!((m.meter_snapshot()[&AudioBusId::MASTER].peak_left - 0.4).abs() < 0.00001);
        }
        assert!(
            shot.position().abs_diff(start + Duration::from_millis(80)) < Duration::from_millis(1)
        );
    }
}
#[test]
fn rejects_excessive_depth_latency_bad_layout_and_unresolved_routes() {
    let mut s = AudioMixSource {
        buses: (0..17)
            .map(|i| {
                bus(
                    &format!("b{i}"),
                    &if i == 0 {
                        "master".into()
                    } else {
                        format!("b{}", i - 1)
                    },
                )
            })
            .collect(),
        ..Default::default()
    };
    assert!(AudioMixGraph::compile(&s).is_err());
    s.buses.truncate(2);
    for b in &mut s.buses {
        b.effects = vec![limit(); 8];
    }
    assert!(matches!(
        AudioMixGraph::compile(&s).unwrap().prepare(48000),
        Err(AudioGraphError::LatencyExceeded { .. })
    ));
    assert!(AudioMixAsset::try_from(s).is_err());
    for s in [
        AudioMixSource {
            buses: vec![bus("a", "unknown")],
            ..Default::default()
        },
        AudioMixSource {
            auxes: vec![aux("voice", "master")],
            ..Default::default()
        },
        AudioMixSource {
            sidechains: vec![duck("sfx", "voice", f32::NAN)],
            ..Default::default()
        },
    ] {
        assert!(AudioMixAsset::try_from(s).is_err());
    }
}
#[cfg(feature = "authoring")]
#[test]
fn snapshot_stack_is_stable_zero_safe_and_atomic() {
    let mix=AudioMixAsset::from_ron(r#"(version:1,snapshots:{"a":(buses:{"sfx":(volume:Some(0.25))}),"b":(buses:{"sfx":(muted:Some(true))})})"#).unwrap();
    let mut m = AudioMixer::mock().unwrap();
    m.apply_mix(&mix).unwrap();
    let layer = SnapshotLayer {
        name: "a",
        priority: 1,
        weight: 0.5,
    };
    let mute = SnapshotLayer {
        name: "b",
        priority: 2,
        weight: 0.5,
    };
    for _ in 0..2 {
        m.blend_snapshots(&mix, &[mute, layer], Duration::ZERO)
            .unwrap();
        assert_eq!(m.bus_settings(&AudioBusId::SFX).unwrap().volume, 0.25);
    }
    assert_eq!(m.bus_settings(&AudioBusId::SFX).unwrap().volume, 0.25);
    assert!(
        m.blend_snapshots(&mix, &[layer; 5], Duration::ZERO)
            .is_err()
    );
    assert_eq!(m.bus_settings(&AudioBusId::SFX).unwrap().volume, 0.25);
}

#[test]
fn overlap_budget_uses_a_bounded_mute_and_preserves_the_source_clock() {
    let mut s = AudioMixSource::default();
    for i in 0..4 {
        let mut b = bus(&format!("echo{i}"), "master");
        b.effects = vec![
            BusEffectConfig::Delay {
                delay_seconds: 1.,
                feedback: 0.,
                damping_hz: None,
                mix: 1.
            };
            8
        ];
        s.buses.push(b);
    }
    let mut m = AudioMixer::mock_with_send_pool(SendPoolConfig { capacity: 0 }).unwrap();
    let plan = AudioMixGraph::compile(&s).unwrap().prepare(48000).unwrap();
    assert!(plan.dsp_bytes > MAX_MIXER_DSP_MEMORY_BYTES / 2);
    m.apply_mix(&AudioMixAsset::try_from(s.clone()).unwrap())
        .unwrap();
    let shot = m.play_one_shot(&clip(0.3), &AudioBusId::SFX).unwrap();
    m.advance_mock(Duration::from_millis(10));
    let pos = shot.position();
    s.buses[0].effects.pop();
    m.apply_mix(&AudioMixAsset::try_from(s).unwrap()).unwrap();
    assert_eq!(pos, shot.position());
    m.advance_mock(Duration::from_millis(10));
    assert!((m.meter_snapshot()[&AudioBusId::MASTER].peak_left - 0.3).abs() < 1e-5);
}
#[test]
fn live_reparent_updates_pause_gates_and_invalid_replacement_keeps_the_plan() {
    let mut m = AudioMixer::mock().unwrap();
    let shot = m.play_one_shot(&clip(0.5), &AudioBusId::SFX).unwrap();
    let mut s = AudioMixSource {
        buses: vec![bus("sfx", "fx"), bus("fx", "master")],
        ..Default::default()
    };
    m.apply_mix(&AudioMixAsset::try_from(s.clone()).unwrap())
        .unwrap();
    m.pause_bus(&AudioBusId::new("fx")).unwrap();
    assert!(shot.is_paused());
    assert!(m.set_mock_sample_rate(96_000));
    let generation = m.graph_generation();
    s.buses[0].effects = vec![limit(); 8];
    let valid_at_reference_rate = AudioMixAsset::try_from(s.clone()).unwrap();
    assert!(m.apply_mix(&valid_at_reference_rate).is_err());
    s.buses[1].effects = vec![limit(); 8];
    assert!(matches!(
        AudioMixAsset::try_from(s),
        Err(AudioMixError::LatencyExceeded { .. })
    ));
    assert_eq!(generation, m.graph_generation());
    m.resume_bus(&AudioBusId::new("fx")).unwrap();
    m.advance_mock(Duration::from_millis(2));
    assert_eq!(m.meter_snapshot()[&AudioBusId::MASTER].peak_left, 0.5);
}

#[test]
fn dry_slots_are_reused_only_after_live_voices_release() {
    let mut m = AudioMixer::mock().unwrap();
    let source = |name: &str| {
        AudioMixAsset::try_from(AudioMixSource {
            buses: vec![bus(name, "master")],
            ..Default::default()
        })
        .unwrap()
    };
    m.apply_mix(&source("old")).unwrap();
    let shot = m
        .play_one_shot(&clip(0.3), &AudioBusId::new("old"))
        .unwrap();
    assert!(m.apply_mix(&source("new")).is_err());
    shot.stop();
    m.apply_mix(&source("new")).unwrap();
    assert!(m.bus(&AudioBusId::new("old")).is_none());
    assert!(m.bus(&AudioBusId::new("new")).is_some());
}
#[cfg(feature = "authoring")]
#[test]
fn director_and_snapshot_layout_validate_before_cooking() {
    let document = r#"(version:1,master:(profile:Some(LowLatency)),music:Some((tempo:(bpm_numerator:127,bpm_denominator:1,beats_per_bar:4),initial_state:"calm",stems:[(name:"wind",clip:"0193a100-1111-7000-8000-000000000002",mode:Streaming)],segments:[(name:"verse",start_frame:0,end_frame:48000,loop_start:Some(100),loop_end:Some(48000),markers:[(name:"beat",frame:23000)])],states:[(name:"calm",segment:"verse",weights:{"wind":1.0})],transitions:[(from:"calm",to:"calm",fade_ms:10.0)])))"#;
    let asset = AudioMixAsset::from_ron(document).unwrap();
    assert_eq!(
        AudioMixAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap(),
        asset
    );
    assert!(AudioMixAsset::from_ron(&document.replace("23000", "48000")).is_err());
    for initial in ["", "absent"] {
        let mut source = asset.source().clone();
        let music = source.music.as_mut().unwrap();
        music.initial_state = initial.into();
        if initial.is_empty() {
            music.states.clear();
            music.transitions.clear();
        }
        assert!(AudioMixAsset::try_from(source).is_err());
    }
    assert!(matches!(
        AudioMixAsset::from_ron(
            r#"(version:1,snapshots:{"bad":(buses:{"sfx":(effects:{0:(cutoff_hz:Some(500.0))})})})"#
        ),
        Err(AudioMixError::UnknownEffect { .. })
    ));
}

#[test]
fn retiring_voice_keeps_its_bus_until_the_release_is_reclaimed() {
    let mut m = AudioMixer::mock().unwrap();
    let mut old = bus("old", "master");
    old.voice_limit = Some(1);
    let mix = AudioMixAsset::try_from(AudioMixSource {
        buses: vec![old],
        ..Default::default()
    })
    .unwrap();
    let replacement = AudioMixAsset::try_from(AudioMixSource::default()).unwrap();
    let options = |p| OneShotOptions::default().with_bus("old").with_priority(p);
    m.apply_mix(&mix).unwrap();
    m.play_one_shot_with(&clip(0.5), options(1)).unwrap();
    m.advance_mock(Duration::from_millis(2));
    let next = m.play_one_shot_with(&clip(0.1), options(2)).unwrap();
    next.stop();
    assert!(m.apply_mix(&replacement).is_err());
    m.advance_mock(Duration::from_millis(10));
    m.apply_mix(&replacement).unwrap();
}
#[test]
fn recycled_slots_never_feed_the_previous_path() {
    for (old_muted, new_muted) in [(false, true), (true, false), (false, false)] {
        let mut m = AudioMixer::mock().unwrap();
        let mut old = bus("old", "voice");
        old.effects.push(BusEffectConfig::Delay {
            delay_seconds: 0.001,
            feedback: 0.,
            damping_hz: None,
            mix: 1.,
        });
        let mut parent = bus("voice", "master");
        parent.volume = 0.1;
        m.apply_mix(
            &AudioMixAsset::try_from(AudioMixSource {
                buses: vec![old, parent],
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        m.set_bus_muted(&AudioBusId::new("old"), old_muted).unwrap();
        m.render_mock_pcm(&mut [0.; 256]);
        m.apply_mix(
            &AudioMixAsset::try_from(AudioMixSource {
                buses: vec![bus("new", "sfx")],
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let new = AudioBusId::new("new");
        m.set_bus_muted(&new, new_muted).unwrap();
        m.play_one_shot(&clip(0.5), &new).unwrap();
        let mut pcm = vec![0.; 4800];
        m.render_mock_pcm(&mut pcm);

        if new_muted {
            assert!(pcm.iter().all(|x| x.abs() < 1e-6));
        } else {
            assert!((pcm[4798] - 0.5).abs() < 1e-5);
            // Delay is a wet insert, not lookahead. The new dry path fades
            // in linearly from zero with no contribution from the old path.
            for (frame, sample) in pcm.iter().step_by(2).take(960).enumerate() {
                assert!(
                    (*sample - 0.5 * frame as f32 / 960.).abs() < 1e-5,
                    "{frame}: {sample}"
                );
            }
        }
    }
}
#[test]
fn structural_edits_preserve_runtime_mutes_across_rebuilds() {
    let mut m = AudioMixer::mock().unwrap();
    let ids = [AudioBusId::MASTER, AudioBusId::SFX, AudioBusId::new("wet")];
    for id in &ids[..2] {
        m.set_bus_muted(id, true).unwrap();
    }
    let mut s = AudioMixSource {
        auxes: vec![aux("wet", "master")],
        ..Default::default()
    };
    for step in 0..4 {
        match step {
            1 => s.buses.push(bus("extra", "sfx")),
            2 => s.master.effects.push(limit()),
            3 => assert!(m.set_mock_sample_rate(96000)),
            _ => (),
        }
        if step != 3 {
            m.apply_mix(&AudioMixAsset::try_from(s.clone()).unwrap())
                .unwrap();
        }
        if step == 0 {
            m.set_bus_muted(&ids[2], true).unwrap();
        }
        for id in &ids {
            assert!(m.bus_settings(id).unwrap().muted);
        }
        m.advance_mock(Duration::from_millis(60));
    }
}
#[test]
fn over_budget_format_is_silent_until_a_valid_plan_returns() {
    let mut m = AudioMixer::mock().unwrap();
    let mut s = AudioMixSource::default();
    s.master.effects = vec![limit(); 8];
    m.apply_mix(&AudioMixAsset::try_from(s).unwrap()).unwrap();
    m.play_one_shot(&clip(0.4), &AudioBusId::SFX).unwrap();
    m.advance_mock(Duration::from_millis(200));
    assert!(!m.set_mock_sample_rate(96000));
    assert!(m.dsp_error().is_some());
    let mut pcm = [1.; 512];
    m.render_mock_pcm(&mut pcm);
    assert_eq!(pcm, [0.; 512]);
    assert!(m.set_mock_sample_rate(48000));
    assert!(m.dsp_error().is_none());
    m.advance_mock(Duration::from_millis(200));
    m.render_mock_pcm(&mut pcm);
    assert!(pcm[510] > 0.3);
}
#[test]
fn profile_removal_restores_host_ceiling_and_delay() {
    let mut m = AudioMixer::mock().unwrap();
    m.set_mastering_profile(MasteringProfile::ProductionSafe)
        .unwrap();
    let mut s = AudioMixSource::default();
    s.master.profile = Some(MasteringProfile::Custom(LookaheadLimiterSettings {
        lookahead_ms: 1.,
        ..Default::default()
    }));
    m.apply_mix(&AudioMixAsset::try_from(s).unwrap()).unwrap();
    m.advance_mock(Duration::from_millis(10));
    assert_eq!(m.master_meter().limiter_delay_frames, 48);
    m.apply_mix(&AudioMixAsset::try_from(AudioMixSource::default()).unwrap())
        .unwrap();
    assert_eq!(m.mastering_profile(), MasteringProfile::ProductionSafe);
    for _ in 0..3 {
        m.play_one_shot(&clip(0.8), &AudioBusId::SFX).unwrap();
    }
    let mut pcm = vec![0.; 4800];
    m.render_mock_pcm(&mut pcm);
    assert_eq!(m.master_meter().limiter_delay_frames, 240);
    assert!(pcm[4798] > 0.7 && pcm.iter().all(|x| x.abs() <= 0.892));
}

#[cfg(feature = "authoring")]
#[test]
fn zero_weight_restores_authored_volume_and_volume_never_sets_mute() {
    let mix = AudioMixAsset::from_ron(
        r#"(version:1,snapshots:{"quiet":(buses:{"sfx":(volume:Some(0.0))})})"#,
    )
    .unwrap();
    let mut mixer = AudioMixer::mock().unwrap();
    mixer.apply_mix(&mix).unwrap();
    for muted in [false, true] {
        mixer.set_bus_muted(&AudioBusId::SFX, muted).unwrap();
        for (weight, volume) in [(1., 0.), (0., 1.)] {
            let layer = SnapshotLayer {
                name: "quiet",
                priority: 1,
                weight,
            };
            mixer
                .blend_snapshots(&mix, &[layer], Duration::ZERO)
                .unwrap();
            let settings = mixer.bus_settings(&AudioBusId::SFX).unwrap();
            assert_eq!(settings.volume, volume);
            assert_eq!(settings.muted, muted);
        }
    }
}
