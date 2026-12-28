use super::mock_audio::add_tone;
use nara_app::App;
use nara_asset::Assets;
use nara_audio::*;
use std::time::Duration;

#[cfg(not(target_family = "wasm"))]
#[test]
fn simultaneous_256_requests_share_one_pool_with_one_result_each() {
    use nara_scene::spatial::{SpatialPlugin, Transform};
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = add_tone(world, 1000);
    let clip = world
        .resource::<Assets<AudioClip>>()
        .get(handle)
        .unwrap()
        .clone();
    world.spawn((AudioListener3d, Transform::IDENTITY));
    for _ in 0..64 {
        world.spawn((
            AudioPlayer::new(handle).with_looping(true),
            SpatialAudio3d::default(),
            Transform::IDENTITY,
        ));
    }
    let stream = super::mock_stream::opus();
    for _ in 0..8 {
        world.spawn(
            AudioStreamPlayer::from_stream(stream.clone())
                .with_looping(true)
                .with_bus(AudioBusId::BGM),
        );
    }
    let mut m = world.resource_mut::<AudioMixer>();
    let mut streams = vec![];
    for _ in 0..8 {
        streams.push(
            m.play_stream(&stream, &AudioBusId::SFX, Default::default())
                .unwrap(),
        );
    }
    for _ in 0..144 {
        let _ = m.play_one_shot(&clip, &AudioBusId::SFX);
    }
    for _ in 0..16 {
        let _ = m.play_one_shot(&clip, &AudioBusId::BGM);
    }
    for _ in 0..16 {
        let _ = m.play_one_shot(&clip, &AudioBusId::VOICE);
    }
    app.step_fixed(Duration::from_millis(2)).unwrap();
    let world = app.world();
    let m = world.resource::<AudioMixer>();
    let totals = m.voice_totals();
    let limits = m.voice_limits();
    let history = m.voice_decisions();
    assert_eq!(history.len(), 256, "{totals:?}");
    for (i, d) in history.iter().enumerate() {
        assert_eq!(d.request_id, (i + 1) as u64);
        assert!(m.causal_why(d.request_id).is_some());
    }
    let ecs = world.resource::<AudioVoiceDiagnostics>();
    assert_eq!(ecs.physical_voices + ecs.virtual_voices, 64);
    assert_eq!(ecs.virtual_voices, totals.voices.virtual_voices as usize);
    assert!(totals.voices.physical as usize <= limits.physical);
    assert!(totals.voices.virtual_voices as usize <= limits.virtual_voices);
    assert!(totals.voices.retiring as usize <= limits.retiring);
    assert!(totals.streaming <= limits.streams);
    assert_eq!(totals.protected_music, 8);
    assert_eq!(totals.protected_dialogue, 8);
    assert!(totals.voices.rejected > 0);
    assert!(totals.voices.stolen > 0);
}
#[test]
fn constrained_victims_generation_and_retirement_slots() {
    let mut m = AudioMixer::mock().unwrap();
    let limits = VoiceAdmissionLimits {
        physical: 2,
        retiring: 1,
        ..m.voice_limits()
    };
    m.set_voice_limits(limits).unwrap();
    let mix = AudioMixAsset::try_from(AudioMixSource {
        buses: vec![AudioBusDef {
            name: "fx".into(),
            voice_limit: Some(1),
            ..Default::default()
        }],
        groups: vec![ConcurrencyGroupDef {
            name: "combat".into(),
            voice_limit: 2,
            buses: vec!["sfx".into(), "fx".into()],
        }],
        ..Default::default()
    })
    .unwrap();
    m.apply_mix(&mix).unwrap();
    let clip = AudioClip::from_mono_f32(48000, &[0.2; 4800]).unwrap();
    let opts = |p| OneShotOptions::default().with_bus("fx").with_priority(p);
    let other = m.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    let first = m.play_one_shot_with(&clip, opts(3)).unwrap();
    assert!(m.play_one_shot_with(&clip, opts(2)).is_err());
    assert_eq!(
        m.voice_decisions().last().unwrap().reason,
        VoiceDecisionReason::GroupLimit
    );
    let next = m.play_one_shot_with(&clip, opts(4)).unwrap();
    first.stop();
    assert!(other.is_playing() && next.is_playing());
    assert!(m.play_one_shot_with(&clip, opts(5)).is_err());
    assert_eq!(
        m.voice_decisions().last().unwrap().reason,
        VoiceDecisionReason::RetirementLimit
    );
    m.advance_mock(Duration::from_millis(10));
    let final_voice = m.play_one_shot_with(&clip, opts(5)).unwrap();
    first.stop();
    assert!(final_voice.is_playing());
    assert_eq!(m.voice_totals().voices.physical, 2);
}
#[test]
fn failed_admission_does_not_advance_bank_or_cooldown() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let w = app.world_mut().unwrap();
    let clips = [add_tone(w, 50), add_tone(w, 90)];
    let mut bank = AudioClipBank::new(clips)
        .with_pitch_range(0.6, 1.4)
        .with_volume_range(0.1, 0.8)
        .with_cooldown_secs(2.)
        .with_bus("missing");
    let mut m = AudioMixer::mock().unwrap();
    let assets = w.resource::<Assets<AudioClip>>();
    let mut reference = bank.clone();
    assert!(bank.play_one_shot(&mut m, assets).is_err());
    assert_eq!(
        m.voice_decisions().last().unwrap().reason,
        VoiceDecisionReason::InvalidRoute
    );
    assert_eq!(bank.clone().select().unwrap(), reference.select().unwrap());
    bank.bus = AudioBusId::SFX;
    assert!(bank.play_one_shot(&mut m, assets).unwrap().is_some());
    assert!(bank.play_one_shot(&mut m, assets).unwrap().is_none());
    assert_eq!(
        m.voice_decisions().last().unwrap().reason,
        VoiceDecisionReason::Cooldown
    );
}
#[cfg(not(target_family = "wasm"))]
#[test]
fn stream_stop_and_drop_cannot_control_recycled_slots() {
    let mut m = AudioMixer::mock().unwrap();
    m.set_voice_limits(VoiceAdmissionLimits {
        streams: 1,
        ..m.voice_limits()
    })
    .unwrap();
    let s = super::mock_stream::opus();
    let mut old = m
        .play_stream(&s, &AudioBusId::SFX, Default::default())
        .unwrap();
    assert!(
        m.play_stream(&s, &AudioBusId::BGM, Default::default())
            .is_err()
    );
    assert_eq!(
        m.voice_decisions().last().unwrap().reason,
        VoiceDecisionReason::DecoderLimit
    );
    old.stop(Duration::ZERO);
    for _ in 0..32 {
        assert_eq!(m.voice_totals().streaming, 1);
        assert!(
            m.play_stream(&s, &AudioBusId::BGM, Default::default())
                .is_err()
        );
    }
    m.advance_mock(Duration::from_millis(2));
    let new = m
        .play_stream(&s, &AudioBusId::SFX, Default::default())
        .unwrap();
    old.seek(Duration::ZERO).unwrap();
    drop(old);
    m.advance_mock(Duration::from_millis(4));
    assert!(new.position() > Duration::ZERO);
    drop(new);
    assert_eq!(m.voice_totals().streaming, 1);
    m.advance_mock(Duration::from_millis(2));
    assert_eq!(m.voice_totals().streaming, 0);
}

#[test]
fn deck_reserves_all_stems_atomically_and_can_retry() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 1000);
    let stems = (0..3)
        .map(|i| MusicStemSpec {
            name: format!("stem-{i}"),
            clip,
            initial_weight: f32::from(i == 0),
        })
        .collect();
    let deck = MusicDeck::new(MusicClock::new(120., 4).unwrap(), stems, vec![]).unwrap();
    world.insert_resource(deck);
    let limits = VoiceAdmissionLimits {
        physical: 2,
        ..Default::default()
    };
    world
        .resource_mut::<AudioMixer>()
        .set_voice_limits(limits)
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<MusicDeck>().error().is_some());
    assert_eq!(
        app.world()
            .resource::<AudioMixer>()
            .voice_totals()
            .voices
            .physical,
        0
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .set_voice_limits(VoiceAdmissionLimits {
            physical: 3,
            ..limits
        })
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<MusicDeck>().error().is_none());
    let t = app.world().resource::<AudioMixer>().voice_totals();
    assert_eq!(t.voices.physical, 3);
    assert_eq!(t.protected_music, 3);
    assert_eq!(t.streaming, 0);
}
#[test]
fn automated_start_cap_does_not_charge_synchronous_starts() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let w = app.world_mut().unwrap();
    let handle = add_tone(w, 1000);
    let clip = w
        .resource::<Assets<AudioClip>>()
        .get(handle)
        .unwrap()
        .clone();
    let mut m = w.resource_mut::<AudioMixer>();
    m.set_voice_limits(VoiceAdmissionLimits {
        automated_starts: 1,
        ..Default::default()
    })
    .unwrap();
    for _ in 0..4 {
        m.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    }
    for _ in 0..2 {
        w.spawn(
            AudioPlayer::new(handle)
                .with_looping(true)
                .with_virtualization(VoiceVirtualization::Virtualize),
        );
    }
    for (physical, virtual_count) in [(5, 1), (6, 0)] {
        app.step_fixed(Duration::from_millis(1)).unwrap();
        let t = app
            .world()
            .resource::<AudioMixer>()
            .causal_snapshot()
            .voices;
        assert_eq!((t.physical, t.virtual_voices), (physical, virtual_count));
    }
}

#[test]
fn virtual_limit_and_promotion_are_recorded_once_per_request() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 1000);
    let limits = VoiceAdmissionLimits {
        physical: 0,
        virtual_voices: 1,
        ..Default::default()
    };
    world
        .resource_mut::<AudioMixer>()
        .set_voice_limits(limits)
        .unwrap();
    for _ in 0..2 {
        world.spawn(
            AudioPlayer::new(clip)
                .with_looping(true)
                .with_virtualization(VoiceVirtualization::Virtualize),
        );
    }
    app.step_fixed(Duration::from_millis(1)).unwrap();
    let mixer = app.world().resource::<AudioMixer>();
    let history = mixer.voice_decisions();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].outcome, VoiceAdmissionOutcome::Virtualized);
    assert_eq!(history[1].outcome, VoiceAdmissionOutcome::Rejected);
    assert_eq!(history[1].reason, VoiceDecisionReason::VirtualLimit);
    assert_eq!(mixer.voice_totals().voices.rejected, 1);
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .set_voice_limits(VoiceAdmissionLimits {
            physical: 1,
            ..limits
        })
        .unwrap();
    app.step_fixed(Duration::from_millis(1)).unwrap();
    let mixer = app.world().resource::<AudioMixer>();
    let history = mixer.voice_decisions();
    assert_eq!(history.len(), 3);
    assert_eq!(history[2].outcome, VoiceAdmissionOutcome::Promoted);
    assert_eq!(history[2].source, history[0].source);
    assert_eq!(mixer.voice_totals().voices.promotions, 1);
}
