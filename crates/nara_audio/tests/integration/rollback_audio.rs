use nara_asset::{Assets, Handle, allocate_anonymous_handle};
use nara_audio::*;
fn cue(tick: u64, clip: Handle<AudioClip>) -> AudioCueIntent {
    AudioCueIntent {
        volume: 1.0,
        pitch: 1.0,
        key: AudioCueKey {
            sim_tick: tick,
            source: AudioSourceId(42),
            cue: CueId(7),
        },
        clip,
        bus: AudioBusId::SFX,
        priority: 2,
        policy: if tick == 105 {
            AudioConfirmationPolicy::ConfirmedOnly
        } else {
            AudioConfirmationPolicy::Speculative {
                grace_frames: 40,
                fade_frames: 80,
            }
        },
        payload_fingerprint: 1,
    }
}
fn render(m: &mut AudioMixer, n: usize) -> Vec<f32> {
    let mut data = vec![0.; 2 * n];
    assert!(m.render_mock_pcm(&mut data));
    data
}
#[test]
fn corrected_five_tick_batches_preserve_pcm_positions_and_tombstones() {
    let mut clips = Assets::default();
    let mut mixer = AudioMixer::mock().unwrap();
    let mut control = AudioMixer::mock().unwrap();
    let mut ledger = AudioRollbackReconciler::default();
    let mut cues = vec![];
    for tick in 101..=105 {
        let h = allocate_anonymous_handle().unwrap();
        let n = if tick == 101 { 200 } else { 16000 };
        let frames: Vec<_> = (0..n)
            .map(|i| {
                if tick == 103 {
                    [0., 0.15]
                } else {
                    [((i % 23) + 1) as f32 / 500., 0.]
                }
            })
            .collect();
        let clip = AudioClip::from_stereo_f32(48000, &frames).unwrap();
        if tick != 103 && tick != 105 {
            control.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
        }
        clips.insert(h, clip);
        let c = cue(tick, h);
        ledger.begin_replay_batch(tick, tick, 0).unwrap();
        ledger
            .record_tick_cues(tick, std::slice::from_ref(&c))
            .unwrap();
        ledger.finish_replay_batch(&mut mixer, &clips).unwrap();
        cues.push(c);
        render(&mut mixer, 800);
        render(&mut control, 800);
    }
    assert!(ledger.voice(cues[0].key).unwrap().is_finished());
    for generation in 1..=5 {
        let before = mixer.master_meter().rendered_frame;
        let pos = ledger.voice(cues[1].key).unwrap().position();
        ledger.begin_replay_batch(101, 105, generation).unwrap();
        for c in &cues {
            ledger
                .record_tick_cues(
                    c.key.sim_tick,
                    if c.key.sim_tick == 103 {
                        &[]
                    } else {
                        std::slice::from_ref(c)
                    },
                )
                .unwrap();
        }
        ledger.finish_replay_batch(&mut mixer, &clips).unwrap();
        assert_eq!(before, mixer.master_meter().rendered_frame);
        assert_eq!(pos, ledger.voice(cues[1].key).unwrap().position());
        for c in &cues {
            assert_eq!(
                ledger.physical_starts(c.key),
                u32::from(c.key.sim_tick != 105)
            );
        }
        let actual = render(&mut mixer, 800);
        let expected = render(&mut control, 800);
        assert!(expected.iter().any(|s| *s > 0.));
        for (a, b) in actual
            .as_chunks::<2>()
            .0
            .iter()
            .zip(expected.as_chunks::<2>().0.iter())
        {
            assert_eq!(a[0], b[0]);
        }
        if generation == 1 {
            assert!(actual[1] > actual[161] && actual[161] > 0.);
        }
        assert!(
            actual[240..]
                .as_chunks::<2>()
                .0
                .iter()
                .all(|p| p[1].abs() < 1e-6)
        );
    }
    assert_eq!(mixer.causal_snapshot().rollback.cancelled, 1);
    assert!(
        ledger
            .settle_confirmed(105, &mut mixer, &Assets::default())
            .is_err()
    );
    for _ in 0..2 {
        ledger.settle_confirmed(105, &mut mixer, &clips).unwrap();
    }
    assert_eq!(ledger.physical_starts(cues[4].key), 0);
    render(&mut mixer, 64);
    assert_eq!(ledger.physical_starts(cues[4].key), 1);
    assert_eq!(mixer.causal_snapshot().rollback.confirmed_tick, Some(105));
}
#[test]
fn generation_reuse_grace_restoration_and_payload_correction() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mut clips = Assets::default();
    let h = allocate_anonymous_handle().unwrap();
    clips.insert(h, AudioClip::from_mono_f32(48000, &[0.1; 1000]).unwrap());
    let mut a = cue(1, h);
    let mut b = a.clone();
    b.key.source = AudioSourceId((1 << 80) + 42);
    let mut ledger = AudioRollbackReconciler::default();
    for batch in [vec![a.clone()], vec![], vec![a.clone(), b.clone()]] {
        ledger.begin_replay_batch(1, 1, 0).unwrap();
        ledger.record_tick_cues(1, &batch).unwrap();
        ledger.finish_replay_batch(&mut mixer, &clips).unwrap();
        render(&mut mixer, 20);
    }
    assert_eq!(ledger.physical_starts(a.key), 1);
    assert_eq!(ledger.physical_starts(b.key), 1);
    a.payload_fingerprint += 1;
    ledger.begin_replay_batch(1, 1, 1).unwrap();
    ledger.record_tick_cues(1, &[a.clone()]).unwrap();
    ledger.finish_replay_batch(&mut mixer, &clips).unwrap();
    assert_eq!(ledger.physical_starts(a.key), 1);
    render(&mut mixer, 64);
    assert_eq!(ledger.physical_starts(a.key), 2);
}

#[test]
fn full_unconfirmed_ledger_is_never_evicted() {
    let mut m = AudioMixer::mock().unwrap();
    let clips = Assets::default();
    let mut ledger = AudioRollbackReconciler::default();
    let h = allocate_anonymous_handle().unwrap();
    ledger.begin_replay_batch(1, 64, 0).unwrap();
    for tick in 1..=64 {
        let cues: Vec<_> = (0..256)
            .map(|id| {
                let mut c = cue(tick, h);
                c.key.cue = CueId(id);
                c.policy = AudioConfirmationPolicy::ConfirmedOnly;
                c
            })
            .collect();
        ledger.record_tick_cues(tick, &cues).unwrap();
    }
    ledger.finish_replay_batch(&mut m, &clips).unwrap();
    ledger.begin_replay_batch(65, 65, 1).unwrap();
    ledger.record_tick_cues(65, &[cue(65, h)]).unwrap();
    assert!(matches!(
        ledger.finish_replay_batch(&mut m, &clips),
        Err(AudioRollbackError::RollbackLedgerPressure)
    ));
    assert_eq!(ledger.snapshot().pending, 16384);
    assert_eq!(m.voice_totals().voices.physical, 0);
}

#[test]
fn partial_confirmation_retries_only_the_missing_suffix() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mut clips = Assets::default();
    let a = cue(105, allocate_anonymous_handle().unwrap());
    let mut b = cue(105, allocate_anonymous_handle().unwrap());
    b.key.cue = CueId(8);
    let mut ledger = AudioRollbackReconciler::default();
    ledger.begin_replay_batch(105, 105, 1).unwrap();
    ledger
        .record_tick_cues(105, &[a.clone(), b.clone()])
        .unwrap();
    ledger.finish_replay_batch(&mut mixer, &clips).unwrap();
    let clip = AudioClip::from_mono_f32(48000, &[0.1; 64]).unwrap();
    clips.insert(a.clip, clip.clone());
    assert!(matches!(
        ledger.settle_confirmed(105, &mut mixer, &clips),
        Err(AudioRollbackError::NotResident)
    ));
    assert_eq!(ledger.state(a.key), Some(nara_app::CueState::Admitted));
    assert_eq!(ledger.physical_starts(a.key), 0);
    assert_eq!(ledger.physical_starts(b.key), 0);
    assert!(ledger.begin_replay_batch(105, 105, 2).is_err());
    render(&mut mixer, 256);
    clips.insert(b.clip, clip);
    for _ in 0..2 {
        ledger.settle_confirmed(105, &mut mixer, &clips).unwrap();
    }
    assert_eq!(ledger.physical_starts(a.key), 1);
    assert_eq!(ledger.physical_starts(b.key), 0);
    render(&mut mixer, 64);
    assert_eq!(ledger.physical_starts(b.key), 1);
    assert_eq!(mixer.causal_snapshot().rollback.pending, 0);
}

#[test]
fn t15_render_start_arbitrates_silent_cancel_and_grace() {
    for (paused, render_first) in [(false, false), (true, true), (false, true)] {
        let mut m = AudioMixer::mock().unwrap();
        let mut clips = Assets::default();
        let c = cue(1, allocate_anonymous_handle().unwrap());
        clips.insert(
            c.clip,
            AudioClip::from_mono_f32(48000, &[0.2; 2048]).unwrap(),
        );
        let mut ledger = AudioRollbackReconciler::default();
        if paused {
            m.pause_bus(&c.bus).unwrap();
        }
        for batch in [std::slice::from_ref(&c), &[]] {
            ledger.begin_replay_batch(1, 1, 0).unwrap();
            ledger.record_tick_cues(1, batch).unwrap();
            ledger.finish_replay_batch(&mut m, &clips).unwrap();
            if !batch.is_empty() {
                assert_eq!(ledger.physical_starts(c.key), 0);
                if render_first {
                    assert_eq!(render(&mut m, 128).iter().any(|s| *s != 0.), !paused);
                }
            }
        }
        if paused {
            m.resume_bus(&c.bus).unwrap();
        }
        let started = render_first && !paused;
        assert_eq!(ledger.physical_starts(c.key), u32::from(started));
        assert_eq!(ledger.snapshot().grace_fades, u64::from(started));
        let pcm = render(&mut m, 256);
        assert_eq!(pcm.iter().any(|s| *s != 0.), started);
        assert!(pcm[300..].iter().all(|s| *s == 0.));
        assert_eq!(ledger.physical_starts(c.key), u32::from(started));
        if started {
            let shot = ledger
                .voice(c.key)
                .expect("started cancelled voice kept in ledger");
            assert_eq!(shot.state(), PlaybackState::Stopped);
            assert!(!shot.is_playing());
        } else {
            assert!(ledger.voice(c.key).is_none());
        }
    }
}

#[test]
fn short_tail_grace_fade_reports_stopped_regardless_of_pcm_chunking() {
    for chunk_frames in [64usize, 128usize] {
        let mut m = AudioMixer::mock().unwrap();
        let mut clips = Assets::default();
        let c = cue(1, allocate_anonymous_handle().unwrap());
        // 148-frame clip: after 128 initial frames only 20 frames remain, shorter than
        // grace (40) + fade (80) = 120 frames, testing 64- vs 128-frame chunk independence.
        clips.insert(
            c.clip,
            AudioClip::from_mono_f32(48000, &[0.2; 148]).unwrap(),
        );
        let mut ledger = AudioRollbackReconciler::default();
        ledger.begin_replay_batch(1, 1, 0).unwrap();
        ledger
            .record_tick_cues(1, std::slice::from_ref(&c))
            .unwrap();
        ledger.finish_replay_batch(&mut m, &clips).unwrap();
        render(&mut m, 128);
        ledger.begin_replay_batch(1, 1, 1).unwrap();
        ledger.record_tick_cues(1, &[]).unwrap();
        ledger.finish_replay_batch(&mut m, &clips).unwrap();
        for _ in 0..(256 / chunk_frames) {
            render(&mut m, chunk_frames);
        }
        let shot = ledger
            .voice(c.key)
            .expect("cancelled short-tail voice kept in ledger");
        assert_eq!(
            shot.state(),
            PlaybackState::Stopped,
            "chunk_frames={chunk_frames}: cancellation must win deterministically over short-tail EOF"
        );
    }
}

#[test]
fn t15_retryable_rejection_does_not_consume_a_start() {
    let mut m = AudioMixer::mock().unwrap();
    let limits = m.voice_limits();
    m.set_voice_limits(VoiceAdmissionLimits {
        physical: 0,
        ..limits
    })
    .unwrap();
    let mut clips = Assets::default();
    let c = cue(1, allocate_anonymous_handle().unwrap());
    clips.insert(
        c.clip,
        AudioClip::from_mono_f32(48000, &[0.2; 1024]).unwrap(),
    );
    let mut ledger = AudioRollbackReconciler::default();
    ledger.begin_replay_batch(1, 1, 0).unwrap();
    ledger
        .record_tick_cues(1, std::slice::from_ref(&c))
        .unwrap();
    assert!(matches!(
        ledger.finish_replay_batch(&mut m, &clips),
        Err(AudioRollbackError::Audio(AudioError::SoundCapacity(_)))
    ));
    assert_eq!(
        ledger.state(c.key),
        Some(nara_app::CueState::RetryableRejected)
    );
    assert_eq!(ledger.snapshot().admissions, 0);
    m.set_voice_limits(limits).unwrap();
    ledger.begin_replay_batch(1, 1, 1).unwrap();
    ledger
        .record_tick_cues(1, std::slice::from_ref(&c))
        .unwrap();
    ledger.finish_replay_batch(&mut m, &clips).unwrap();
    assert_eq!(ledger.snapshot().admissions, 1);
    assert_eq!(ledger.physical_starts(c.key), 0);
    assert!(render(&mut m, 128).iter().any(|s| *s > 0.));
    assert_eq!(ledger.physical_starts(c.key), 1);
}

#[test]
fn restoring_a_partly_faded_cue_keeps_its_original_sample_position() {
    let mut mixer = AudioMixer::mock().unwrap();
    let mut reference = AudioMixer::mock().unwrap();
    let mut clips = Assets::default();
    let handle = allocate_anonymous_handle().unwrap();
    let samples: Vec<_> = (0..4096).map(|i| ((i % 37) + 1) as f32 / 512.).collect();
    let clip = AudioClip::from_mono_f32(48000, &samples).unwrap();
    reference.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    clips.insert(handle, clip);
    let mut ledger = AudioRollbackReconciler::default();
    let mut intent = cue(1, handle);
    intent.policy = AudioConfirmationPolicy::Speculative {
        grace_frames: 0,
        fade_frames: 256,
    };
    for (generation, count) in [(0, 128), (1, 128), (2, 512)] {
        ledger.begin_replay_batch(1, 1, generation).unwrap();
        ledger
            .record_tick_cues(
                1,
                if generation == 1 {
                    &[]
                } else {
                    std::slice::from_ref(&intent)
                },
            )
            .unwrap();
        ledger.finish_replay_batch(&mut mixer, &clips).unwrap();
        let actual = render(&mut mixer, count);
        let expected = render(&mut reference, count);
        match generation {
            0 => assert_eq!(actual, expected),
            1 => assert!(actual[240] > 0. && actual[240] < expected[240]),
            _ => {
                assert!(actual[0] > 0. && actual[0] < expected[0]);
                assert_eq!(actual[512..], expected[512..]);
            }
        }
        assert_eq!(ledger.physical_starts(intent.key), 1);
        assert_eq!(ledger.snapshot().duplicate_starts, 0);
    }
}

#[test]
fn gain_and_pitch_are_normalized_before_reconciliation_and_reach_pcm() {
    let mut ledger = AudioRollbackReconciler::default();
    let mut clips = Assets::default();
    let handle = allocate_anonymous_handle().unwrap();
    let frames: Vec<_> = (0..8192).map(|i| (i % 31) as f32 / 256.).collect();
    clips.insert(handle, AudioClip::from_mono_f32(48000, &frames).unwrap());
    let mut mixer = AudioMixer::mock().unwrap();
    let mut reference = AudioMixer::mock().unwrap();
    let mut intent = cue(1, handle);
    for (generation, volume, pitch) in [(0, 0.35, 1.5), (1, 0.35, 1.5), (2, 3., 0.1), (3, 2., 0.25)]
    {
        intent.volume = volume;
        intent.pitch = pitch;
        ledger.begin_replay_batch(1, 1, generation).unwrap();
        ledger
            .record_tick_cues(1, std::slice::from_ref(&intent))
            .unwrap();
        ledger.finish_replay_batch(&mut mixer, &clips).unwrap();
        if generation == 0 {
            reference
                .play_one_shot_with(
                    clips.get(handle).unwrap(),
                    OneShotOptions::default().with_volume(0.35).with_pitch(1.5),
                )
                .unwrap();
            let pcm = render(&mut mixer, 256);
            assert!(pcm.iter().any(|&s| s > 0.));
            assert_eq!(pcm, render(&mut reference, 256));
        } else {
            render(&mut mixer, 256);
        }
        assert_eq!(
            ledger.physical_starts(intent.key),
            if generation < 2 { 1 } else { 2 }
        );
        assert_eq!(ledger.snapshot().duplicate_starts, 0);
    }
    let before = ledger.snapshot();
    ledger.begin_replay_batch(1, 2, 4).unwrap();
    ledger.record_tick_cues(1, &[cue(1, handle)]).unwrap();
    let mut invalid = cue(2, handle);
    invalid.pitch = f32::NAN;
    assert!(ledger.record_tick_cues(2, &[invalid]).is_err());
    assert!(ledger.finish_replay_batch(&mut mixer, &clips).is_err());
    assert_eq!(ledger.snapshot(), before);
    render(&mut mixer, 128);
    assert_eq!(ledger.physical_starts(intent.key), 2);
}
