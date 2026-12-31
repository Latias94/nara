use std::time::Duration;

use kira::{
    Frame,
    info::MockInfoBuilder,
    sound::{Sound, static_sound::StaticSoundData},
};
use nara_app::App;
use nara_asset::allocate_anonymous_handle;

use super::*;
use crate::AudioPlugin;

pub(super) fn test_deck() -> MusicDeck {
    MusicDeck::new(
        MusicClock::new(120.0, 4).unwrap(),
        vec![
            MusicStemSpec {
                name: "waves".into(),
                clip: allocate_anonymous_handle().unwrap(),
                initial_weight: 1.0,
            },
            MusicStemSpec {
                name: "wind".into(),
                clip: allocate_anonymous_handle().unwrap(),
                initial_weight: 0.0,
            },
        ],
        vec![
            MusicStateMix::new("calm", [1.0, 0.0]),
            MusicStateMix::new("warning", [0.75, 0.25]),
            MusicStateMix::new("storm", [0.25, 0.75]),
            MusicStateMix::new("typhoon", [0.0, 1.0]),
        ],
    )
    .unwrap()
}

pub(super) fn clip(frames: &[Frame]) -> AudioClip {
    AudioClip::from_data(StaticSoundData {
        sample_rate: 48_000,
        frames: frames.into(),
        settings: Default::default(),
        slice: None,
    })
}

fn app_before_start() -> App {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let deck = test_deck();
    let world = app.world_mut().unwrap();
    for stem in deck.stems() {
        world
            .resource_mut::<Assets<AudioClip>>()
            .insert(stem.clip, clip(&[Frame::from_mono(0.25); 16]));
    }
    world.insert_resource(deck);
    app
}

fn app_with_deck() -> App {
    let mut app = app_before_start();
    app.update_with_delta(Duration::ZERO).unwrap();
    app
}

fn advance(app: &mut App, ms: u64) {
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .advance_mock(Duration::from_millis(ms));
}

fn cue(app: &mut App, name: &str, quantize: BeatQuantize, duration: f32) {
    app.world_mut()
        .unwrap()
        .resource_mut::<MusicDeck>()
        .transition_to_state(name, quantize, duration)
        .unwrap();
}

fn weights(app: &App) -> [f32; 2] {
    let deck = app.world().resource::<MusicDeck>();
    [deck.stem_weight(0).unwrap(), deck.stem_weight(1).unwrap()]
}

#[test]
fn beat_and_bar_math_uses_strict_next_boundaries() {
    let mut clock = MusicClock::new(120.0, 4).unwrap();
    assert_eq!(clock.seconds_until_next_beat(), 0.5);
    assert_eq!(clock.seconds_until_next_bar(), 2.0);
    clock.advance(Duration::from_millis(1750));
    assert_eq!(clock.beat_position(), 3.5);
    assert_eq!((clock.bar_index(), clock.beat_in_bar()), (0, 3));
    assert_eq!(clock.seconds_until_next_beat(), 0.25);
    assert_eq!(clock.seconds_until_next_bar(), 0.25);
    clock.advance(Duration::from_millis(250));
    assert_eq!((clock.bar_index(), clock.beat_in_bar()), (1, 0));
    assert_eq!(clock.seconds_until_next_bar(), 2.0);
    let mut stepped = MusicClock::new(120.0, 4).unwrap();
    for _ in 0..200 {
        stepped.advance(Duration::from_millis(10));
    }
    assert_eq!(stepped.beat_position(), clock.beat_position());
    assert_eq!(stepped.seconds_until_next_bar(), 2.0);
    assert!(MusicClock::new(f32::NAN, 4).is_err());
    assert!(MusicClock::new(120.0, 0).is_err());
    assert_eq!(
        MusicClock::new(120.0, 3)
            .unwrap()
            .boundary(BeatQuantize::NextHalfBar),
        0.75
    );
}

#[test]
fn mock_quantizes_at_sample_boundaries_and_consumes_fade_overshoot() {
    for (quantize, boundary) in [
        (BeatQuantize::NextBeat, 500),
        (BeatQuantize::NextHalfBar, 1000),
        (BeatQuantize::NextBar, 2000),
    ] {
        let mut app = app_with_deck();
        advance(&mut app, 125);
        cue(&mut app, "typhoon", quantize, 0.0);
        advance(&mut app, boundary - 126);
        assert_eq!(weights(&app), [1.0, 0.0]);
        advance(&mut app, 1);
        assert_eq!(weights(&app), [0.0, 1.0]);
        cue(&mut app, "calm", BeatQuantize::NextBeat, 0.5);
        advance(&mut app, 750);
        assert_eq!(weights(&app), [0.5, 0.5]);
        advance(&mut app, 250);
        assert_eq!(weights(&app), [1.0, 0.0]);
    }
}

#[test]
fn immediate_mix_and_future_cue_can_share_a_callback() {
    let mut app = app_with_deck();
    cue(&mut app, "warning", BeatQuantize::Immediate, 0.0);
    cue(&mut app, "storm", BeatQuantize::NextBeat, 0.0);
    advance(&mut app, 1);
    assert_eq!(weights(&app), [0.75, 0.25]);
    advance(&mut app, 499);
    assert_eq!(weights(&app), [0.25, 0.75]);
}

#[test]
fn validation_rejects_ambiguous_mixes_and_clamps_finite_power() {
    let deck = test_deck();
    let mut stems = deck.stems().to_vec();
    let clock = deck.clock();
    assert!(matches!(
        MusicDeck::new(
            clock,
            stems.clone(),
            vec![MusicStateMix::new("short", [1.0])]
        ),
        Err(MusicError::InvalidMix)
    ));
    assert!(matches!(
        MusicDeck::new(
            clock,
            stems.clone(),
            vec![MusicStateMix::new("same", [0.0, 1.0]); 2]
        ),
        Err(MusicError::InvalidMix)
    ));
    stems[0].initial_weight = -0.25;
    let deck = MusicDeck::new(clock, stems, vec![MusicStateMix::new("loud", [1.5, -2.0])]).unwrap();
    assert_eq!(deck.stem_weight(0), Some(0.0));
    assert_eq!(deck.states[0].weights, [1.0, 0.0]);
}

#[test]
fn latest_request_replaces_queued_and_already_received_cues() {
    let mut app = app_with_deck();
    cue(&mut app, "warning", BeatQuantize::NextBeat, 0.0);
    advance(&mut app, 125);
    cue(&mut app, "typhoon", BeatQuantize::NextBeat, 0.0);
    cue(&mut app, "storm", BeatQuantize::NextBar, 0.0);
    advance(&mut app, 375);
    assert_eq!(weights(&app), [1.0, 0.0]);
    advance(&mut app, 1500);
    assert_eq!(weights(&app), [0.25, 0.75]);
    cue(&mut app, "warning", BeatQuantize::NextBar, 0.0);
    cue(&mut app, "calm", BeatQuantize::Immediate, 0.0);
    advance(&mut app, 2000);
    assert_eq!(weights(&app), [1.0, 0.0]);
}

#[test]
fn equal_power_crossfade_and_silent_stem_keep_the_same_pcm_phase() {
    let mut deck = test_deck();
    let mut clips = Assets::default();
    let [left, right] = [deck.stems[0].clip, deck.stems[1].clip];
    clips.insert(left, clip(&[Frame::new(1.0, 0.0); 4]));
    clips.insert(
        right,
        clip(&[Frame::ZERO, Frame::new(0.0, 1.0), Frame::ZERO, Frame::ZERO]),
    );
    let readers = deck.readers.take().unwrap().into_inner().unwrap();
    let returned = std::sync::Weak::new();
    let mut sound = MusicSound::new(&deck, readers, &clips, returned);
    let info = MockInfoBuilder::new().build();
    let dt = 1.0 / 48_000.0;
    sound.process_one(dt, &info);
    deck.transition_to_state("typhoon", BeatQuantize::Immediate, 0.5)
        .unwrap();
    sound.on_start_processing();
    assert_eq!(deck.stem_weight(1), Some(0.0));
    let mut block = [Frame::ZERO; 120];
    for _ in 0..100 {
        sound.process(&mut block, dt, &info);
    }
    assert_eq!(deck.stem_weight(1), Some(0.5));
    let mid = sound.process_one(dt, &info);
    assert!((mid.left - mid.right).abs() < 1e-5);
    assert!((mid.left * mid.left + mid.right * mid.right - 1.0).abs() < 1e-5);
    for _ in 0..100 {
        sound.process(&mut block, dt, &info);
    }
    assert_eq!(deck.stem_weight(1), Some(1.0));
    assert_eq!(deck.stem_weight(0), Some(0.0));
}

#[test]
fn waits_for_all_stems_then_follows_realtime_and_bgm_pause() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let deck = test_deck();
    let handles = [deck.stems[0].clip, deck.stems[1].clip];
    let world = app.world_mut().unwrap();
    world.insert_resource(deck);
    let tick = Duration::from_millis(25);
    for (i, handle) in handles.into_iter().enumerate() {
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<AudioClip>>()
            .insert(handle, clip(&[Frame::from_mono(0.2); 8]));
        app.update_with_delta(tick).unwrap();
        let clock = app.world().resource::<MusicDeck>().clock();
        assert!((clock.elapsed_seconds() - i as f64 * tick.as_secs_f64()).abs() < 1e-9);
    }
    let before = app.world().resource::<MusicDeck>().clock();
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .pause_bus(&AudioBusId::BGM)
        .unwrap();
    app.update_with_delta(tick).unwrap();
    assert_eq!(app.world().resource::<MusicDeck>().clock(), before);
    let world = app.world_mut().unwrap();
    let deck = world.remove_resource::<MusicDeck>().unwrap();
    let activity = deck.voice.as_ref().unwrap().activity();
    drop(deck);
    assert!(!activity.active());
}

#[test]
fn interrupted_ramps_restart_from_the_audible_mix_and_reject_invalid_commands() {
    let mut app = app_with_deck();
    cue(&mut app, "typhoon", BeatQuantize::Immediate, 1.0);
    advance(&mut app, 500);
    assert_eq!(weights(&app), [0.5, 0.5]);
    {
        let mut deck = app.world_mut().unwrap().resource_mut::<MusicDeck>();
        deck.set_stem_weight(1, -1.0, 0.5).unwrap();
        assert_eq!(
            deck.set_stem_weight(2, 0.0, 0.5),
            Err(MusicError::UnknownStem(2))
        );
        assert_eq!(
            deck.set_stem_weight(1, f32::NAN, 0.5),
            Err(MusicError::InvalidWeight)
        );
        assert_eq!(
            deck.transition_to_state("calm", BeatQuantize::Immediate, -1.0),
            Err(MusicError::InvalidFade)
        );
        assert_eq!(
            deck.transition_to_state("missing", BeatQuantize::Immediate, 0.0),
            Err(MusicError::UnknownState)
        );
    }
    advance(&mut app, 250);
    assert_eq!(weights(&app)[1], 0.25);
    advance(&mut app, 250);
    assert_eq!(weights(&app), [0.0, 0.0]);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn steady_mock_rendering_and_crossfades_neither_allocate_nor_free() {
    use crate::test_allocations::CALLBACK_ALLOCATIONS;
    let mut app = app_with_deck();
    let world = app.world_mut().unwrap();
    let mut deck = world.remove_resource::<MusicDeck>().unwrap();
    let mut mixer = world.resource_mut::<AudioMixer>();
    let tick = Duration::from_millis(4);
    for _ in 0..5 {
        mixer.advance_mock(tick);
    }
    CALLBACK_ALLOCATIONS.set(Some(0));
    for _ in 0..50 {
        mixer.advance_mock(tick);
    }
    deck.transition_to_state("typhoon", BeatQuantize::NextBeat, 0.5)
        .unwrap();
    for _ in 0..200 {
        mixer.advance_mock(tick);
    }
    let count = CALLBACK_ALLOCATIONS.replace(None);
    assert_eq!(count, Some(0));
    assert_eq!(deck.stem_weight(1), Some(1.0));
}

#[test]
fn next_bar_replaces_pending_zone_and_fallback_before_the_boundary() {
    let mut app = app_with_deck();
    for (replacement, before, after) in [
        ("calm", [1.0, 0.0], [1.0, 0.0]),
        ("storm", [1.0, 0.0], [0.25, 0.75]),
        ("calm", [0.25, 0.75], [1.0, 0.0]),
    ] {
        cue(&mut app, "typhoon", BeatQuantize::NextBar, 0.0);
        advance(&mut app, 1200);
        cue(&mut app, replacement, BeatQuantize::NextBar, 0.0);
        advance(&mut app, 799);
        assert_eq!(weights(&app), before);
        advance(&mut app, 1);
        assert_eq!(weights(&app), after);
    }
}

#[test]
fn last_stage_can_replace_a_cue_before_the_first_deck_start() {
    use nara_ecs::{IntoScheduleConfigs, ResMut};
    let mut app = app_before_start();
    cue(&mut app, "typhoon", BeatQuantize::NextBar, 0.0);
    app.add_systems(
        nara_app::CoreStage::Last,
        (|mut deck: ResMut<MusicDeck>| {
            assert!(deck.voice.is_none());
            deck.transition_to_state("storm", BeatQuantize::NextBar, 0.0)
                .unwrap();
        })
        .before(crate::MusicDeckSet::Start),
    )
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let deck = app.world().resource::<MusicDeck>();
    assert!(deck.voice.is_some());
    assert_eq!(deck.order, 2);
    advance(&mut app, 1999);
    assert_eq!(weights(&app), [1.0, 0.0]);
    advance(&mut app, 1);
    assert_eq!(weights(&app), [0.25, 0.75]);
}

#[test]
fn rejected_music_publish_preserves_pending_cue_and_readers_for_retry() {
    let mut app = app_before_start();
    let mut deck = app
        .world_mut()
        .unwrap()
        .remove_resource::<MusicDeck>()
        .unwrap();
    let mut mixer = AudioMixer::mock().unwrap();
    let clips = app.world().resource::<Assets<AudioClip>>();
    deck.transition_to_state("typhoon", BeatQuantize::Immediate, 0.)
        .unwrap();
    mixer.change_epoch_after_prepare();
    assert!(matches!(
        deck.start(&mut mixer, clips),
        Err(AudioError::OutputChanged)
    ));
    assert!(deck.readers.is_some());
    deck.start(&mut mixer, clips).unwrap();
    let mut pcm = [0.; 256];
    assert!(mixer.render_mock_pcm(&mut pcm));
    assert!(pcm.iter().any(|s| s.abs() > 0.01));
    assert_eq!(deck.stem_weight(1), Some(1.));
}

#[test]
fn prefetch_rejects_cross_output_and_stale_epoch_including_deferred_prime() {
    let mut app = app_before_start();
    let deck = app
        .world_mut()
        .unwrap()
        .remove_resource::<MusicDeck>()
        .unwrap();
    let clips = app.world().resource::<Assets<AudioClip>>();
    let rule = MusicRule {
        from: None,
        to: 1,
        quantize: MusicQuantization::Immediate,
        fade_frames: 0,
        stinger: None,
    };
    let score = MusicScore {
        tempo: Default::default(),
        initial_state: 0,
        segments: vec![],
        transitions: vec![rule],
        default_transition: None,
        stingers: vec![],
    };
    let mut director = MusicDirector::new(deck, score, 48000).unwrap();
    let mut target = AudioMixer::mock().unwrap();
    let mut other = AudioMixer::mock().unwrap();
    director.start(&mut target, clips).unwrap();
    assert!(matches!(
        director.start(&mut other, clips),
        Err(AudioError::OutputChanged)
    ));
    assert_eq!(other.audio_epoch(), target.audio_epoch());
    let stream = crate::AudioStream::from_bytes(crate::stream::test_ogg::fixture()).unwrap();
    let prime = |mixer: &AudioMixer| {
        let mut p = MusicPrefetch::from_stream(stream.clone());
        p.prime(mixer, 0..stream.frame_count()).unwrap();
        p
    };
    assert_eq!(
        director.request_stream(1, prime(&other)),
        Err(MusicError::StalePrefetch)
    );
    assert_eq!(other.voice_totals().streaming, 0);
    let stale = prime(&target);
    target
        .render_control()
        .unwrap()
        .epoch_counter()
        .fetch_add(1, Ordering::Release);
    assert_eq!(
        director.request_stream(1, stale),
        Err(MusicError::StalePrefetch)
    );
    assert_eq!(target.voice_totals().streaming, 0);
    assert_eq!(director.scheduled_frame(), None);
    director
        .request_stream(1, MusicPrefetch::from_stream(stream.clone()))
        .unwrap();
    director
        .waiting_mut()
        .unwrap()
        .prime(&other, 0..stream.frame_count())
        .unwrap();
    assert!(matches!(director.update(), Err(AudioError::OutputChanged)));
    assert_eq!(director.scheduled_frame(), None);
    assert_eq!(other.voice_totals().streaming, 0);
    director.request_stream(1, prime(&target)).unwrap();
    assert_eq!(target.voice_totals().streaming, 1);
}

#[test]
fn media_policy_ducks_pauses_and_keeps_cutscene_music_without_overriding_bus_pause() {
    use nara_app::{
        EffectivePauseState, MediaPolicy, PauseOwnerId, PausePolicy, PauseReason, PauseReasonSet,
        SessionPauseMode,
    };
    let mut app = app_with_deck();
    let render = |app: &mut App, reason, mode, expected| {
        let world = app.world_mut().unwrap();
        world.resource_mut::<PausePolicy>().mode = mode;
        let mut reasons = PauseReasonSet::default();
        reasons.acquire(reason, PauseOwnerId(1));
        world.insert_resource(reasons);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().resource::<EffectivePauseState>().media,
            expected
        );
        let mut pcm = [0.; 1024];
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<AudioMixer>()
                .render_mock_pcm(&mut pcm)
        );
        pcm[1023]
    };
    let keep = render(
        &mut app,
        PauseReason::Cutscene,
        SessionPauseMode::SinglePlayer,
        MediaPolicy::Keep,
    );
    assert!(keep > 0.1);
    let duck = render(
        &mut app,
        PauseReason::PlatformOverlay,
        SessionPauseMode::MultiplayerKeepSim,
        MediaPolicy::Duck,
    );
    assert!((duck - keep * 0.25).abs() < 0.0001);
    let pause = render(
        &mut app,
        PauseReason::Background,
        SessionPauseMode::MultiplayerKeepSim,
        MediaPolicy::Pause,
    );
    assert_eq!(pause, 0.);
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .pause_bus(&AudioBusId::BGM)
        .unwrap();
    assert_eq!(
        render(
            &mut app,
            PauseReason::Cutscene,
            SessionPauseMode::SinglePlayer,
            MediaPolicy::Keep
        ),
        0.
    );
}

#[test]
fn evicted_pcm_is_charged_once_until_the_last_deck_or_one_shot_retires() {
    use nara_asset::MemoryLedgerResource;
    use nara_core::{MemoryDomain, MemoryLedger};
    for deck_first in [true, false] {
        let mut app = App::new();
        app.add_plugin(AudioPlugin::mock()).unwrap();
        let ledger = MemoryLedger::default();
        let used = || ledger.domain_used(MemoryDomain::CpuAudioPcm);
        let world = app.world_mut().unwrap();
        world.insert_resource(MemoryLedgerResource::new(ledger.clone()));
        let deck = test_deck();
        let clip = clip(&[Frame::from_mono(0.25); 4800]);
        let size = clip.pcm_byte_len();
        let handles: Vec<_> = deck.stems().iter().map(|s| s.clip).collect();
        for &handle in &handles {
            world
                .resource_mut::<Assets<AudioClip>>()
                .insert(handle, clip.clone());
        }
        world.insert_resource(deck);
        let shot = world
            .resource_mut::<AudioMixer>()
            .play_one_shot(&clip, &AudioBusId::SFX)
            .unwrap();
        drop(clip);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(used(), size);
        for handle in handles {
            app.world_mut()
                .unwrap()
                .resource_mut::<Assets<AudioClip>>()
                .remove(handle);
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(used(), size);
        for remove_deck in [deck_first, !deck_first] {
            if remove_deck {
                app.world_mut()
                    .unwrap()
                    .remove_resource::<MusicDeck>()
                    .unwrap();
                advance(&mut app, 5);
            } else {
                advance(&mut app, 120);
                assert_eq!(shot.state(), crate::PlaybackState::Finished);
            }
            app.update_with_delta(Duration::ZERO).unwrap();
            assert_eq!(used(), if remove_deck == deck_first { size } else { 0 });
        }
    }
}
