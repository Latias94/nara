use super::*;

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn priority_replacement_and_completion_audit_the_entire_main_track() {
    use crate::test_allocations::{CallbackCounts, measure_callback};
    let mut mixer = AudioMixer::mock().unwrap();
    mixer
        .set_mastering_profile(MasteringProfile::ProductionSafe)
        .unwrap();
    let clip = AudioClip::from_mono_f32(48000, &[0.5; 512]).unwrap();
    let mut voices = Vec::new();
    for _ in 0..128 {
        voices.push(mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap());
    }
    let audit = |mixer: &mut AudioMixer, samples: &mut [f32]| {
        let renderer = mixer.backend.mock_renderer();
        assert_eq!(
            measure_callback(|| {
                renderer.on_start_processing();
                renderer.process(samples, 2);
                renderer.on_start_processing();
            }),
            CallbackCounts::default()
        );
    };
    audit(&mut mixer, &mut [0.; 256]);
    assert!(mixer.master_meter().pre_limiter_peak > 1.);
    let replacement = mixer
        .play_one_shot_with(&clip, crate::OneShotOptions::default().with_priority(1))
        .unwrap();
    assert_eq!(voices[0].state(), crate::PlaybackState::Stopped);
    audit(&mut mixer, &mut [0.; 2048]);
    assert_eq!(replacement.state(), crate::PlaybackState::Finished);
    assert_eq!(mixer.render_control().unwrap().reclaim(), 129);
    assert_eq!(mixer.master_meter().hard_clip_samples, 0);
}
#[test]
fn both_clock_modes_share_one_master_history_and_sidechain() {
    let setup = || {
        let mut mixer = AudioMixer::mock().unwrap();
        mixer
            .set_mastering_profile(MasteringProfile::LowLatency)
            .unwrap();
        mixer
            .set_bus_ducking(
                &AudioBusId::SFX,
                BusDucking {
                    threshold: 0.1,
                    attack: Duration::from_millis(6),
                    ..Default::default()
                },
            )
            .unwrap();
        let clip = AudioClip::from_mono_f32(48000, &[0.8; 4096]).unwrap();
        let voices = [
            (AudioBusId::SFX, AudioClockMode::Gameplay),
            (AudioBusId::VOICE, AudioClockMode::Realtime),
        ]
        .map(|(bus, clock)| {
            mixer
                .start_sound(
                    &clip,
                    &bus,
                    VoiceSettings {
                        clock_mode: Some(clock),
                        ..Default::default()
                    },
                )
                .unwrap()
        });
        (mixer, voices)
    };
    let (mut host, voices) = setup();
    let (mut device, reference) = setup();
    for (ticks, ms) in [(2, 10), (1, 0), (0, 5), (3, 7)] {
        let before = host.master_meter().rendered_frame;
        for _ in 0..ticks {
            host.advance_clock(Duration::from_millis(5), AudioClockMode::Gameplay);
        }
        assert_eq!(host.master_meter().rendered_frame, before);
        host.advance_clock(Duration::from_millis(ms), AudioClockMode::Realtime);
        let renderer = device.backend.mock_renderer();
        renderer.on_start_processing();
        renderer.process(&mut vec![0.; ms as usize * 96], 2);
        renderer.on_start_processing();
        assert_eq!(host.master_meter(), device.master_meter());
        assert_eq!(host.meter_snapshot(), device.meter_snapshot());
        for i in 0..2 {
            assert_eq!(voices[i].handle.position(), reference[i].handle.position());
        }
    }
    let snapshot = host.causal_snapshot();
    assert_eq!(snapshot.master.rendered_frame, 1056);
    assert_eq!(snapshot.master.limiter_delay_frames, 48);
    assert!(snapshot.master.gain_reduction_db > 0.);
    assert_eq!(
        snapshot.transport.rendered_frame,
        host.backend_diagnostics().rendered_frames
    );
}

#[test]
fn spatial_send_taps_reserve_budget_lazily_and_release_it_after_reclaim() {
    let mut mixer = AudioMixer::mock().unwrap();
    let room = AudioSendId::new("room");
    mixer
        .add_reverb_send(room, ReverbSendConfig::default())
        .unwrap();
    let (slot, revision) = mixer.spatial_send_route("room").unwrap();
    let mut wet = SpatialSendLevels::default();
    wet[slot] = SpatialSend {
        revision,
        level: 1.0,
    };
    let budget = mixer.master.effects.budget().clone();
    let baseline = budget.used_bytes();
    let clip = AudioClip::from_data(kira::sound::static_sound::StaticSoundData {
        sample_rate: 48_000,
        frames: [Frame::from_mono(0.5); 48].into(),
        settings: Default::default(),
        slice: None,
    });
    let settings = VoiceSettings {
        clock_mode: Some(AudioClockMode::Gameplay),
        looping: true,
        ..Default::default()
    };
    let mut voice = mixer
        .start_sound(&clip, &AudioBusId::SFX, settings)
        .unwrap();
    assert!(voice.set_spatial_sends(SpatialSendLevels::default()));
    assert!(!voice.has_spatial_send_tap());
    assert_eq!(budget.used_bytes(), baseline);
    let mut retired = mixer
        .start_sound(&clip, &AudioBusId::SFX, settings)
        .unwrap();
    retired.release();
    assert!(!retired.set_spatial_sends(wet));
    assert!(!retired.has_spatial_send_tap());
    assert_eq!(budget.used_bytes(), baseline);

    let limit = crate::MAX_MIXER_DSP_MEMORY_BYTES;
    let rest = budget.reserve(limit - baseline);
    assert!(!voice.set_spatial_sends(wet));
    assert!(!voice.has_spatial_send_tap());
    assert_eq!(budget.used_bytes(), limit);
    drop(rest);

    assert!(voice.set_spatial_sends(wet));
    assert!(voice.has_spatial_send_tap());
    let wet_bytes = budget.used_bytes();
    assert!(wet_bytes > baseline);
    assert!(budget.check(limit - baseline).is_err());
    mixer.advance_mock(Duration::from_millis(1));
    voice.release();
    assert!(!voice.set_spatial_sends(wet));
    drop(voice);
    assert_eq!(budget.used_bytes(), wet_bytes);
    mixer.advance_mock(Duration::ZERO);
    assert_eq!(budget.used_bytes(), baseline);

    // Also reclaim a published tap when its voice is removed before the callback adopts it.
    let mut voice = mixer
        .start_sound(&clip, &AudioBusId::SFX, settings)
        .unwrap();
    assert!(voice.set_spatial_sends(wet));
    assert_eq!(budget.used_bytes(), wet_bytes);
    voice.release();
    drop(voice);
    mixer.advance_mock(Duration::from_millis(1));
    assert_eq!(budget.used_bytes(), baseline);
}

#[test]
fn master_limiter_sanitizes_nonfinite_input_and_recovers() {
    let mut mixer = AudioMixer::mock().unwrap();
    mixer
        .set_master_limiter(crate::LookaheadLimiterSettings::default())
        .unwrap();
    let frames = [Frame::new(f32::NAN, f32::INFINITY); 960]
        .into_iter()
        .chain([Frame::new(0.5, 0.25); 960]);
    mixer
        .sound_bus(&AudioBusId::SFX)
        .unwrap()
        .play(kira::sound::static_sound::StaticSoundData {
            sample_rate: 48_000,
            frames: frames.collect(),
            settings: Default::default(),
            slice: None,
        })
        .unwrap();
    for _ in 0..22 {
        mixer.advance_mock(Duration::from_millis(1));
        assert_eq!(
            mixer.meter_snapshot()[&AudioBusId::MASTER],
            AudioBusMeter::default()
        );
    }
    mixer.advance_mock(Duration::from_millis(10));
    assert_eq!(
        mixer.meter_snapshot()[&AudioBusId::MASTER],
        AudioBusMeter {
            peak_left: 0.5,
            peak_right: 0.25
        }
    );
    assert_eq!(mixer.master_limiter().gain_reduction_db(), 0.0);
}

#[test]
#[cfg(feature = "device")]
fn device_startup_failure_keeps_a_usable_mock_mixer() {
    let mut mixer = AudioMixer::open_device(
        SendPoolConfig::default(),
        MasteringProfile::Measurement,
        crate::FIRST_EPOCH,
        |_, _| Err(String::from("no output device")),
    )
    .unwrap();

    assert_eq!(mixer.output(), AudioOutput::Mock);
    assert_eq!(mixer.device_error(), Some("no output device"));
    mixer.set_bus_volume(&AudioBusId::SFX, 0.5).unwrap();
    mixer.advance_mock(Duration::from_millis(16));
    assert_eq!(mixer.bus_settings(&AudioBusId::SFX).unwrap().volume, 0.5);
}

#[test]
fn asynchronous_worklet_rejection_exposes_fallback_and_keeps_voices() {
    let sends = SendPoolConfig::default();
    let (builder, controls) =
        AudioMixer::main_track(sends, MasteringProfile::Measurement, crate::FIRST_EPOCH).unwrap();
    let failure = Arc::new(std::sync::OnceLock::new());
    let backend = OutputBackend::starting_web_audio(builder, sends.capacity, Arc::clone(&failure));
    let mut mixer = AudioMixer::with_backend(backend, controls).unwrap();
    let voice = mixer
        .sound_bus(&AudioBusId::SFX)
        .unwrap()
        .play(kira::sound::static_sound::StaticSoundData {
            sample_rate: 48_000,
            frames: vec![Frame::from_mono(0.5); 4_800].into(),
            settings: Default::default(),
            slice: None,
        })
        .unwrap();
    assert_eq!(mixer.output(), AudioOutput::Device);
    assert_eq!(mixer.device_error(), None);
    mixer.advance_mock(Duration::from_millis(20));
    assert_eq!(voice.handle.position(), 0.0);

    let diagnostic = "WebAudio loading the worklet module failed (CSP denied Blob URL)";
    failure.set(diagnostic.to_owned()).unwrap();
    assert_eq!(mixer.output(), AudioOutput::Mock);
    assert_eq!(mixer.device_error(), Some(diagnostic));
    mixer.advance_mock(Duration::from_millis(20));
    assert!((voice.handle.position() - 0.02).abs() < 0.001);
}

#[test]
fn protected_roles_follow_nested_buses_and_signed_silence_loses_first() {
    let mut m = AudioMixer::mock().unwrap();
    let clip = AudioClip::from_mono_f32(48000, &[0.2; 1024]).unwrap();
    for (root, name) in [(AudioBusId::BGM, "score"), (AudioBusId::VOICE, "speech")] {
        let child = AudioBusId::new(name);
        m.create_sub_bus(child.clone(), root).unwrap();
        let leaf = AudioBusId::new(format!("{name}-leaf"));
        m.create_sub_bus(leaf.clone(), child).unwrap();
        m.play_one_shot(&clip, &leaf).unwrap();
    }
    let totals = m.voice_totals();
    assert_eq!((totals.protected_music, totals.protected_dialogue), (1, 1));
    m.set_voice_limits(VoiceAdmissionLimits {
        physical: 4,
        ..m.voice_limits()
    })
    .unwrap();
    let mut start = |gain, priority| {
        m.start_sound(
            &clip,
            &AudioBusId::SFX,
            VoiceSettings {
                gain,
                priority,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let loud = start(1., 1);
    let silent = start(-0., 1);
    let _next = start(1., 2);
    assert!(silent.was_stolen() && !loud.was_stolen());
}

#[test]
fn live_graph_reparent_moves_protection_with_the_voice() {
    let mut mixer = AudioMixer::mock().unwrap();
    let clip = AudioClip::from_mono_f32(48000, &[0.2; 1024]).unwrap();
    let child = AudioBusId::new("narration");
    mixer
        .create_sub_bus(child.clone(), AudioBusId::BGM)
        .unwrap();
    let voice = mixer.play_one_shot(&clip, &child).unwrap();
    assert_eq!(mixer.voice_totals().protected_music, 1);
    for (parent, dialogue) in [(AudioBusId::VOICE, 1), (AudioBusId::SFX, 0)] {
        let mut source = mixer.live_source();
        source
            .buses
            .iter_mut()
            .find(|b| b.name == child.as_str())
            .unwrap()
            .parent = parent.to_string();
        mixer
            .install_graph(AudioMixGraph::compile(&source).unwrap())
            .unwrap();
        let counts = mixer.voice_totals();
        assert_eq!(
            (counts.protected_music, counts.protected_dialogue),
            (0, dialogue)
        );
        assert!(voice.is_playing());
    }
}
