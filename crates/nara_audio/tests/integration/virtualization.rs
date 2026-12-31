use super::mock_audio::add_tone;
use nara_app::{App, FixedBytes};
use nara_audio::prelude::*;
use nara_ecs::{Entity, bevy_ecs::system::RunSystemOnce};
use nara_scene::spatial::{SpatialPlugin, Transform};
use std::time::Duration;

const STEP: Duration = Duration::from_millis(10);

fn digest(app: &App, emitters: &[Entity]) -> Vec<u8> {
    let ordinal = |e: Entity| Some(e.to_bits());
    let mut bytes = FixedBytes::new(&ordinal);
    app.encode_fixed_checkpoints(emitters, &mut bytes);
    bytes.try_finish().unwrap()
}

#[test]
fn harbor_500_spatial_loops_keep_phase_and_replay_every_allocation() {
    for limit in [32, 64] {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
            .unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(AudioVoiceBudget {
            max_physical_voices: limit,
            audibility_threshold: 0.001,
        });
        // Reconciliation does not render. Leave room for the entire previous
        // audible cohort to retire while the virtual replay advances.
        world
            .resource_mut::<AudioMixer>()
            .set_voice_limits(nara_audio::VoiceAdmissionLimits {
                retiring: 128,
                ..Default::default()
            })
            .unwrap();
        let clip = add_tone(world, 173);
        let listener = world.spawn((AudioListener3d, Transform::IDENTITY)).id();
        let emitters: Vec<_> = (0..500)
            .map(|i| {
                world
                    .spawn((
                        AudioPlayer::new(clip).with_looping(true),
                        SpatialAudio3d {
                            min_distance: 1.0,
                            max_distance: 180.0,
                            doppler_factor: 0.0,
                        },
                        Transform::from_xyz(i as f32 * 1000.0 / 499.0, 0.0, 0.0),
                    ))
                    .id()
            })
            .collect();
        // Start at the west shore. The first step admits the players at phase zero.
        app.step_fixed(STEP).unwrap();
        let checkpoint = app.capture_fixed_timeline().unwrap();
        let baseline = digest(&app, &emitters);
        let mut frames = Vec::new();
        for replay in [false, true] {
            if replay {
                app.restore_fixed_timeline(&checkpoint).unwrap();
                assert_eq!(digest(&app, &emitters), baseline);
                app.world_mut()
                    .unwrap()
                    .run_system_once(nara_audio::reconcile_audio_voices)
                    .unwrap();
            }
            let initial = *app.world().resource::<AudioVoiceDiagnostics>();
            let mut promoted = 0;
            let mut demoted = 0;
            let mut physical = [false; 500];
            for tick in 0..=120u32 {
                if tick > 0 {
                    let x = tick.min(120 - tick) as f32 * (1000.0 / 60.0);
                    app.world_mut()
                        .unwrap()
                        .get_mut::<Transform>(listener)
                        .unwrap()
                        .translation
                        .x = x;
                    if replay {
                        let before = *app.world().resource::<AudioVoiceDiagnostics>();
                        app.step_fixed_simulation(STEP).unwrap();
                        assert_eq!(*app.world().resource::<AudioVoiceDiagnostics>(), before);
                        assert!(
                            digest(&app, &emitters) == frames[tick as usize],
                            "simulation diverged at {tick}"
                        );
                        app.world_mut()
                            .unwrap()
                            .run_system_once(nara_audio::reconcile_audio_voices)
                            .unwrap();
                    } else {
                        app.step_fixed(STEP).unwrap();
                    }
                }
                let expected = Duration::from_millis(u64::from(tick) * 10 % 173);
                let diagnostics = *app.world().resource::<AudioVoiceDiagnostics>();
                assert_eq!(
                    (diagnostics.physical_voices, diagnostics.virtual_voices),
                    (limit, 500 - limit)
                );
                for (i, &entity) in emitters.iter().enumerate() {
                    let p = app.world().get::<AudioPlayback>(entity).unwrap();
                    assert_eq!(p.position(), Some(expected), "tick {tick}, emitter {i}");
                    assert!(matches!(
                        p.state(),
                        PlaybackState::Playing | PlaybackState::Virtual
                    ));
                    let active = p.state() == PlaybackState::Playing;
                    if tick > 0 && active != physical[i] {
                        if active {
                            promoted += 1;
                        } else {
                            demoted += 1;
                        }
                    }
                    physical[i] = active;
                }
                assert_eq!(physical.iter().filter(|&&v| v).count(), limit);
                assert_eq!(
                    (
                        diagnostics.promotions - initial.promotions,
                        diagnostics.demotions - initial.demotions
                    ),
                    (promoted, demoted)
                );
                match tick {
                    0 | 120 => assert!(physical[0] && !physical[499]),
                    30 | 90 => assert!(physical[250] && !physical[0] && !physical[499]),
                    60 => assert!(physical[499] && !physical[0]),
                    _ => (),
                }
                let bytes = digest(&app, &emitters);
                if replay {
                    assert!(bytes == frames[tick as usize], "replay diverged at {tick}");
                } else {
                    frames.push(bytes);
                }
            }
            assert!(promoted >= 2 * (500 - limit) as u64);
            if !replay {
                println!(
                    "harbor ticks=120 emitters=500 physical={limit} virtual={} promotions={promoted} demotions={demoted} west_phase_ms={}",
                    500 - limit,
                    1200 % 173
                );
            }
        }
    }
}

#[test]
fn threshold_priority_and_path_gain_control_residency() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(AudioVoiceBudget {
        max_physical_voices: 1,
        audibility_threshold: 0.2,
    });
    let clip = add_tone(world, 100);
    let child = AudioBusId::new("port");
    world
        .resource_mut::<AudioMixer>()
        .create_sub_bus(child.clone(), AudioBusId::SFX)
        .unwrap();
    let player = AudioPlayer::new(clip)
        .with_virtualization(VoiceVirtualization::Virtualize)
        .with_looping(true);
    let first = world.spawn(player.clone().with_bus(child)).id();
    world
        .resource_mut::<AudioMixer>()
        .add_bus(AudioBusId::new("other"))
        .unwrap();
    let second = world
        .spawn(player.with_volume(0.8).with_bus(AudioBusId::new("other")))
        .id();
    let check = |app: &mut App, expected: Option<Entity>| {
        app.step_fixed(STEP).unwrap();
        for entity in [first, second] {
            let p = app.world().get::<AudioPlayback>(entity).unwrap();
            assert_eq!(p.is_virtual(), Some(entity) != expected);
        }
    };
    check(&mut app, Some(first));
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .set_bus_volume(&AudioBusId::SFX, 0.5)
        .unwrap();
    check(&mut app, Some(second));
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayer>(first)
        .unwrap()
        .priority = 1;
    check(&mut app, Some(first));
    app.world_mut()
        .unwrap()
        .entity_mut(first)
        .insert(AudioOcclusion {
            factor: 1.0,
            min_gain: 0.25,
        });
    check(&mut app, Some(second));
    for (volume, expected) in [
        (0.2, None),
        (0.255, None),
        (0.27, Some(second)),
        (0.255, Some(second)),
    ] {
        app.world_mut()
            .unwrap()
            .resource_mut::<AudioMixer>()
            .set_bus_volume(&AudioBusId::MASTER, volume)
            .unwrap();
        check(&mut app, expected);
    }
}

#[test]
fn virtual_clocks_pause_seek_wrap_and_finish() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
    let clip = add_tone(world, 37);
    let player = AudioPlayer::new(clip).with_virtualization(VoiceVirtualization::Virtualize);
    let once = world.spawn(player.clone()).id();
    let [game, real] = [AudioClockMode::Gameplay, AudioClockMode::Realtime].map(|mode| {
        world
            .spawn(
                player
                    .clone()
                    .with_clock_mode(mode)
                    .with_looping(true)
                    .with_pitch(2.0),
            )
            .id()
    });
    let phase = |app: &App, e| {
        app.world()
            .get::<AudioPlayback>(e)
            .unwrap()
            .position()
            .unwrap()
    };
    app.step_fixed(STEP).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_app::RuntimeTimeSettings>()
        .set_paused(true);
    let before = phase(&app, game);
    app.update_with_delta(STEP * 5).unwrap();
    assert_eq!(phase(&app, game), before);
    let paused = app.world().get::<AudioPlayback>(game).unwrap();
    assert!(paused.is_paused() && paused.is_virtual());
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_app::RuntimeTimeSettings>()
        .set_paused(false);
    app.update_with_delta(Duration::ZERO).unwrap();
    let resumed = app.world().get::<AudioPlayback>(game).unwrap();
    assert!(!resumed.is_paused() && resumed.is_virtual());
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_app::RuntimeTimeSettings>()
        .set_paused(true);
    assert_eq!(phase(&app, real), Duration::from_millis(26));
    let mut playback = app
        .world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(real)
        .unwrap();
    playback.pause();
    playback.seek(Duration::from_millis(17));
    app.update_with_delta(STEP).unwrap();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(phase(&app, real), Duration::from_millis(17));
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(real)
        .unwrap()
        .resume();
    app.update_with_delta(STEP).unwrap();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(phase(&app, real), Duration::ZERO);
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .pause_all();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(phase(&app, real), Duration::ZERO);
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioMixer>()
        .resume_all();
    app.step_fixed(STEP * 5).unwrap();
    assert!(
        app.world()
            .get::<AudioPlayback>(once)
            .unwrap()
            .is_finished()
    );
    assert_eq!(phase(&app, game), before + Duration::from_millis(26));
}

#[test]
fn a_real_track_steal_returns_at_the_current_phase_after_the_shot_finishes() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 93);
    let shot = add_tone(world, 25);
    let emitters: Vec<_> = (0..128)
        .map(|_| {
            world
                .spawn(
                    AudioPlayer::new(clip)
                        .with_looping(true)
                        .with_virtualization(VoiceVirtualization::Virtualize),
                )
                .id()
        })
        .collect();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    let shot = world
        .resource::<nara_asset::Assets<AudioClip>>()
        .get(shot)
        .unwrap()
        .clone();
    world
        .resource_mut::<AudioMixer>()
        .play_one_shot_with(&shot, OneShotOptions::default().with_priority(8))
        .unwrap();
    app.step_fixed(STEP).unwrap();
    let displaced = emitters
        .iter()
        .copied()
        .find(|&e| app.world().get::<AudioPlayback>(e).unwrap().is_virtual())
        .unwrap();
    let diagnostics = app.world().resource::<AudioVoiceDiagnostics>();
    assert_eq!(
        (diagnostics.physical_voices, diagnostics.virtual_voices),
        (127, 1)
    );
    for _ in 0..3 {
        app.step_fixed(STEP).unwrap();
    }
    let playback = app.world().get::<AudioPlayback>(displaced).unwrap();
    assert_eq!(playback.state(), PlaybackState::Playing);
    assert_eq!(playback.position(), Some(STEP * 4));
    let diagnostics = app.world().resource::<AudioVoiceDiagnostics>();
    assert_eq!((diagnostics.promotions, diagnostics.demotions), (1, 1));
}

#[test]
fn equal_scores_use_entity_order_and_only_a_clear_challenger_displaces_the_winner() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
    let clip = add_tone(world, 45);
    let player = AudioPlayer::new(clip)
        .with_looping(true)
        .with_virtualization(VoiceVirtualization::Virtualize);
    let mut pair = [world.spawn(player.clone()).id(), world.spawn(player).id()];
    pair.sort_by_key(|e| e.to_bits());
    let [incumbent, challenger] = pair;
    for (gain, displaced) in [(1.0, false), (1.04, false), (1.06, true)] {
        app.world_mut()
            .unwrap()
            .get_mut::<AudioPlayer>(challenger)
            .unwrap()
            .volume = gain;
        app.step_fixed(STEP).unwrap();
        assert_eq!(
            app.world()
                .get::<AudioPlayback>(incumbent)
                .unwrap()
                .is_virtual(),
            displaced
        );
    }
}

fn loop_player(world: &mut nara_ecs::World) -> AudioPlayer {
    AudioPlayer::new(add_tone(world, 173))
        .with_looping(true)
        .with_virtualization(VoiceVirtualization::Virtualize)
}

#[test]
fn mixed_competitors_and_mixer_overrides_do_not_change_fixed_replay() {
    for case in 0..3 {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
            .unwrap();
        let world = app.world_mut().unwrap();
        let player = loop_player(world);
        let e = world
            .spawn((
                player.clone(),
                SpatialAudio3d::default(),
                Transform::from_xyz(2., 0., 0.),
            ))
            .id();
        let listener = world.spawn((AudioListener3d, Transform::IDENTITY)).id();
        world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
        match case {
            0 => {
                world.spawn(
                    player
                        .with_priority(9)
                        .with_virtualization(VoiceVirtualization::Kill),
                );
            }
            1 => {
                world.spawn(
                    player
                        .with_priority(9)
                        .with_clock_mode(AudioClockMode::Realtime),
                );
            }
            _ => {
                let clip = world
                    .resource::<nara_asset::Assets<AudioClip>>()
                    .get(player.clip)
                    .unwrap()
                    .clone();
                for _ in 0..128 {
                    world
                        .resource_mut::<AudioMixer>()
                        .play_one_shot_with(&clip, OneShotOptions::default().with_priority(10))
                        .unwrap();
                }
            }
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        app.step_fixed(STEP).unwrap();
        assert!(app.world().get::<AudioPlayback>(e).unwrap().is_virtual());
        let checkpoint = app.capture_fixed_timeline().unwrap();
        let base = digest(&app, &[e]);
        let world = app.world_mut().unwrap();
        let mut mixer = world.resource_mut::<AudioMixer>();
        mixer.set_bus_muted(&AudioBusId::SFX, true).unwrap();
        mixer.set_bus_volume(&AudioBusId::MASTER, 0.25).unwrap();
        mixer.pause_bus(&AudioBusId::SFX).unwrap();
        assert_eq!(base, digest(&app, &[e]));
        app.step_fixed(STEP).unwrap();
        let expected = digest(&app, &[e]);
        assert_eq!(
            app.world().get::<AudioPlayback>(e).unwrap().position(),
            Some(STEP)
        );
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(listener)
            .unwrap()
            .translation
            .x = 9.;
        assert_ne!(expected, digest(&app, &[e]));
        app.world_mut()
            .unwrap()
            .get_mut::<SpatialAudio3d>(e)
            .unwrap()
            .max_distance = 7.;
        app.world_mut()
            .unwrap()
            .resource_mut::<nara_app::RuntimeTimeSettings>()
            .set_paused(true);
        app.restore_fixed_timeline(&checkpoint).unwrap();
        assert_eq!(base, digest(&app, &[e]));
        assert_eq!(
            app.world()
                .get::<Transform>(listener)
                .unwrap()
                .translation
                .x,
            0.
        );
        assert_eq!(
            *app.world().get::<SpatialAudio3d>(e).unwrap(),
            SpatialAudio3d::default()
        );
        app.world_mut()
            .unwrap()
            .resource_mut::<AudioMixer>()
            .resume_bus(&AudioBusId::SFX)
            .unwrap();
        app.step_fixed_simulation(STEP).unwrap();
        assert_eq!(expected, digest(&app, &[e]));
    }
}

#[test]
fn ownership_transitions_restore_existing_host_players_in_both_directions() {
    for case in 0..3 {
        let mut app = App::new();
        app.add_plugin(AudioPlugin::mock()).unwrap();
        let world = app.world_mut().unwrap();
        let mut fixed = loop_player(world);
        if case == 2 {
            fixed.virtualization = None;
        }
        let host = match case {
            0 => fixed.clone().with_clock_mode(AudioClockMode::Realtime),
            1 => fixed.clone().with_virtualization(VoiceVirtualization::Kill),
            _ => fixed.clone(),
        };
        let e = world.spawn(host.clone()).id();
        app.update_with_delta(STEP * 2).unwrap();
        let before = app.capture_fixed_timeline().unwrap();
        app.world_mut()
            .unwrap()
            .entity_mut(e)
            .insert((fixed.clone(), SpatialAudio3d::default()));
        app.step_fixed_simulation(STEP).unwrap();
        let during = app.capture_fixed_timeline().unwrap();
        app.restore_fixed_timeline(&before).unwrap();
        assert_eq!(app.world().get::<AudioPlayer>(e), Some(&host));
        assert!(app.world().get::<SpatialAudio3d>(e).is_none());
        app.restore_fixed_timeline(&during).unwrap();
        assert_eq!(app.world().get::<AudioPlayer>(e), Some(&fixed));
        assert!(app.world().get::<SpatialAudio3d>(e).is_some());
    }
}

#[test]
fn authored_ids_order_listeners_and_competing_voices_across_spawn_orders() {
    use nara_scene::EntityIdentity;
    let identity = |n: u32| EntityIdentity(format!("{n:032x}").parse().unwrap());
    for order in [[1, 2], [2, 1]] {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
            .unwrap();
        let world = app.world_mut().unwrap();
        let player = loop_player(world);
        world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
        let pair = order.map(|id| {
            world.spawn((
                identity(id),
                AudioListener3d,
                Transform::from_xyz(if id == 1 { 0. } else { 1000. }, 0., 0.),
            ));
            world
                .spawn((
                    identity(id + 2),
                    player.clone(),
                    SpatialAudio3d::default(),
                    Transform::IDENTITY,
                ))
                .id()
        });
        app.step_fixed(STEP).unwrap();
        for (e, id) in pair.into_iter().zip(order) {
            let playback = app.world().get::<AudioPlayback>(e).unwrap();
            assert_eq!(playback.effective_gain(), Some(1.));
            assert_eq!(playback.is_virtual(), id == 2);
        }
    }
}

#[test]
fn disabled_players_release_slots_even_with_custom_filters_and_zero_budget() {
    use nara_ecs::{Component, bevy_ecs::entity_disabling::Disabled};
    #[derive(Component)]
    struct Hidden;
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<Hidden>();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
    let player = loop_player(world);
    let first = world.spawn(player.clone().with_priority(2)).id();
    let other = world.spawn(player).id();
    for step in 0..5 {
        let world = app.world_mut().unwrap();
        match step {
            1 => {
                world.entity_mut(first).insert(Disabled);
            }
            2 => {
                world.entity_mut(first).remove::<Disabled>();
            }
            3 => {
                world.entity_mut(first).insert(Hidden);
                world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
            }
            4 => {
                world.entity_mut(first).remove::<Hidden>();
                world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
            }
            _ => (),
        }
        app.step_fixed(STEP).unwrap();
        let world = app.world();
        assert_eq!(
            world.resource::<AudioVoiceDiagnostics>().physical_voices,
            usize::from(step != 3)
        );
        assert_eq!(
            world.get::<AudioPlayback>(first).unwrap().is_virtual(),
            step == 1 || step == 3
        );
        assert_eq!(
            world.get::<AudioPlayback>(other).unwrap().is_virtual(),
            step != 1
        );
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn blocked_sfx_refunds_budget_to_voice_and_preserves_reserved_stream() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let player = loop_player(world);
    let clip = world
        .resource::<nara_asset::Assets<AudioClip>>()
        .get(player.clip)
        .unwrap()
        .clone();
    let mut mixer = world.resource_mut::<AudioMixer>();
    let stream = super::mock_stream::opus();
    let reserved = mixer
        .play_stream(&stream, &AudioBusId::SFX, Default::default())
        .unwrap();
    for _ in 0..127 {
        mixer
            .play_one_shot_with(&clip, OneShotOptions::default().with_priority(255))
            .unwrap();
    }
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
    let blocked = world.spawn(player.clone().with_priority(255)).id();
    let fallback = world.spawn(player.with_bus(AudioBusId::VOICE)).id();
    app.step_fixed(STEP).unwrap();
    assert!(
        app.world()
            .get::<AudioPlayback>(blocked)
            .unwrap()
            .is_virtual()
    );
    assert!(
        !app.world()
            .get::<AudioPlayback>(fallback)
            .unwrap()
            .is_virtual()
    );
    assert_eq!(
        app.world()
            .resource::<AudioVoiceDiagnostics>()
            .physical_voices,
        1
    );
    assert_eq!(reserved.state(), PlaybackState::Playing);
}

#[test]
fn same_pass_preemption_counts_only_live_voices() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let player = loop_player(world);
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 129;
    let mut all: Vec<_> = (0..128).map(|_| world.spawn(player.clone()).id()).collect();
    app.step_fixed(STEP).unwrap();
    let winner = app.world_mut().unwrap().spawn(player.with_priority(5)).id();
    all.push(winner);
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let d = world.resource::<AudioVoiceDiagnostics>();
    assert_eq!(
        (d.physical_voices, d.virtual_voices, d.demotions),
        (128, 1, 1)
    );
    assert_eq!(
        all.iter()
            .filter(|&&e| world.get::<AudioPlayback>(e).unwrap().is_virtual())
            .count(),
        1
    );
    assert!(!world.get::<AudioPlayback>(winner).unwrap().is_virtual());
}

#[test]
fn direct_logical_delta_finishes_once_and_wakes_loop_in_phase() {
    let mut world = nara_ecs::World::new();
    nara_audio::setup_audio(&mut world, AudioMixer::mock().unwrap());
    let player = loop_player(&mut world);
    let once = world.spawn(player.clone().with_looping(false)).id();
    let looping = world.spawn(player).id();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
    world
        .run_system_once(nara_audio::update_audio_players)
        .unwrap();
    world
        .resource_mut::<AudioMixer>()
        .advance_logical(Duration::from_millis(400));
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 2;
    for _ in 0..3 {
        world
            .run_system_once(nara_audio::update_audio_players)
            .unwrap();
        assert!(world.get::<AudioPlayback>(once).unwrap().is_finished());
        assert_eq!(
            world.get::<AudioPlayback>(looping).unwrap().position(),
            Some(Duration::from_millis(54))
        );
        assert_eq!(world.resource::<AudioVoiceDiagnostics>().physical_voices, 1);
    }
}

#[test]
fn fade_rewinds_with_remaining_time_and_clip_fingerprint_changes_digest() {
    use nara_asset::{Assets, allocate_anonymous_handle};
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let player = loop_player(world);
    let e = world.spawn(player.clone()).id();
    let other = allocate_anonymous_handle().unwrap();
    let mut bytes = super::mock_audio::tone_wav(173);
    bytes[44] ^= 1;
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(other, AudioClip::from_bytes(bytes).unwrap());
    let initial = digest(&app, &[e]);
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayer>(e)
        .unwrap()
        .clip = other;
    assert_ne!(initial, digest(&app, &[e]));
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(e)
        .unwrap()
        .stop_with_fade(STEP * 4);
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let middle = digest(&app, &[e]);
    for replay in [false, true] {
        if replay {
            app.restore_fixed_timeline(&checkpoint).unwrap();
            assert_eq!(middle, digest(&app, &[e]));
        }
        for i in 1..=3 {
            if replay {
                app.step_fixed_simulation(STEP).unwrap();
            } else {
                app.step_fixed(STEP).unwrap();
            }
            assert_eq!(
                app.world().get::<AudioPlayback>(e).unwrap().state() == PlaybackState::Stopped,
                i == 3
            );
        }
    }
}

#[test]
fn simulation_only_finishes_are_observed_once_at_presentation() {
    use nara_ecs::{On, ResMut, Resource};
    #[derive(Default, Resource)]
    struct Notifications(usize);
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.init_resource::<Notifications>();
    world.add_observer(|_: On<AudioFinished>, mut count: ResMut<Notifications>| count.0 += 1);
    let clip = add_tone(world, 5);
    let e = world
        .spawn(AudioPlayer::one_shot(clip).with_virtualization(VoiceVirtualization::Virtualize))
        .id();
    app.step_fixed(STEP).unwrap();
    for _ in 0..2 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    assert_eq!(app.world().resource::<Notifications>().0, 0);
    assert!(app.world().get::<AudioPlayback>(e).unwrap().is_finished());
    for _ in 0..2 {
        app.world_mut()
            .unwrap()
            .run_system_once(nara_audio::reconcile_audio_voices)
            .unwrap();
    }
    assert_eq!(app.world().resource::<Notifications>().0, 1);
    assert!(app.world().get_entity(e).is_err());
}

#[test]
fn full_bus_with_spare_global_budget_preserves_exact_elected_voices() {
    for (reserved, budgets) in [(false, [128usize, 129, 128]), (true, [127, 128, 127])] {
        let mut app = App::new();
        app.add_plugin(AudioPlugin::mock()).unwrap();
        let (entities, clip) = {
            let world = app.world_mut().unwrap();
            let clip = add_tone(world, 173);
            if reserved {
                let shot = world
                    .resource::<nara_asset::Assets<AudioClip>>()
                    .get(clip)
                    .unwrap()
                    .clone();
                world
                    .resource_mut::<AudioMixer>()
                    .play_one_shot_with(&shot, OneShotOptions::default().with_priority(255))
                    .unwrap();
            }
            let player = AudioPlayer::new(clip)
                .with_looping(true)
                .with_virtualization(VoiceVirtualization::Virtualize);
            let entities: Vec<_> = (0..512).map(|_| world.spawn(player.clone()).id()).collect();
            (entities, clip)
        };
        let _ = clip;
        app.world_mut()
            .unwrap()
            .resource_mut::<AudioVoiceBudget>()
            .max_physical_voices = budgets[0];
        for _ in 0..2 {
            app.step_fixed(STEP).unwrap();
        }
        let baseline: Vec<_> = entities
            .iter()
            .copied()
            .filter(|&e| !app.world().get::<AudioPlayback>(e).unwrap().is_virtual())
            .collect();
        assert_eq!(baseline.len(), budgets[0]);
        for budget in budgets {
            app.world_mut()
                .unwrap()
                .resource_mut::<AudioVoiceBudget>()
                .max_physical_voices = budget;
            app.step_fixed(STEP).unwrap();
            let elected: Vec<_> = entities
                .iter()
                .copied()
                .filter(|&e| !app.world().get::<AudioPlayback>(e).unwrap().is_virtual())
                .collect();
            assert_eq!(elected, baseline, "reserved={reserved} budget={budget}");
            let diag = app.world().resource::<AudioVoiceDiagnostics>();
            assert_eq!(diag.physical_voices, budgets[0]);
            assert_eq!(diag.virtual_voices, entities.len() - budgets[0]);
            assert_eq!((diag.promotions, diag.demotions), (0, 0));
        }
    }
}

#[test]
fn ecs_budget_respects_protected_dialogue() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let w = app.world_mut().unwrap();
    w.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
    let player = loop_player(w);
    let voice = w.spawn(player.clone().with_bus(AudioBusId::VOICE)).id();
    app.step_fixed(STEP).unwrap();
    let sfx = app
        .world_mut()
        .unwrap()
        .spawn(player.with_priority(255))
        .id();
    app.step_fixed(STEP).unwrap();
    assert!(
        !app.world()
            .get::<AudioPlayback>(voice)
            .unwrap()
            .is_virtual()
    );
    assert!(app.world().get::<AudioPlayback>(sfx).unwrap().is_virtual());
    assert_eq!(
        app.world()
            .resource::<AudioMixer>()
            .voice_totals()
            .protected_dialogue,
        1
    );
}

#[test]
fn failed_ecs_admission_keeps_the_incumbent_and_success_reserves_the_release() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
    let player = loop_player(world);
    let first = world.spawn(player.clone()).id();
    app.step_fixed(STEP).unwrap();
    let w = app.world_mut().unwrap();
    let next = w.spawn(player.with_priority(255)).id();
    for retiring in [0, 1] {
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<AudioMixer>()
            .set_voice_limits(nara_audio::VoiceAdmissionLimits {
                retiring,
                ..Default::default()
            })
            .unwrap();
        if retiring == 0 {
            app.step_fixed(STEP).unwrap();
        } else {
            world
                .run_system_once(nara_audio::reconcile_audio_voices)
                .unwrap();
        }
        let world = app.world();
        assert_eq!(
            world.get::<AudioPlayback>(first).unwrap().is_virtual(),
            retiring == 1
        );
        assert_eq!(
            world.get::<AudioPlayback>(next).unwrap().is_virtual(),
            retiring == 0
        );
        assert_eq!(
            world
                .resource::<AudioMixer>()
                .voice_totals()
                .voices
                .retiring,
            retiring as u32
        );
    }
}

#[test]
fn audio_checkpoint_does_not_latch_policy_pause() {
    use nara_app::{PauseOwnerId, PauseReason, PauseReasonSet, RuntimeTimeSettings};
    use nara_ecs::bevy_ecs::change_detection::DetectChanges;
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 173);
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
    let e = world
        .spawn(AudioPlayer::new(clip).with_virtualization(VoiceVirtualization::Virtualize))
        .id();
    app.step_fixed(STEP).unwrap();
    let state = |app: &App| app.world().get::<AudioPlayback>(e).unwrap().state();
    assert_eq!(state(&app), PlaybackState::Virtual);
    let owner = PauseOwnerId(12);
    app.world_mut()
        .unwrap()
        .resource_mut::<PauseReasonSet>()
        .acquire(PauseReason::UserMenu, owner);
    app.update_with_delta(STEP).unwrap();
    assert!(
        app.world()
            .resource::<RuntimeTimeSettings>()
            .policy_paused()
    );
    assert_eq!(state(&app), PlaybackState::Paused);
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let before = digest(&app, &[e]);
    app.world_mut()
        .unwrap()
        .resource_mut::<PauseReasonSet>()
        .release(PauseReason::UserMenu, owner);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(!app.world().resource::<RuntimeTimeSettings>().paused());
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.5)
        .unwrap();
    assert_eq!(before, digest(&app, &[e]));
    app.restore_fixed_timeline(&checkpoint).unwrap();
    let clock = app.world().resource::<RuntimeTimeSettings>();
    assert!(!clock.explicit_paused());
    assert!(!clock.paused());
    assert_eq!(clock.time_scale(), 1.0);
    assert_eq!(state(&app), PlaybackState::Virtual);
    app.step_fixed(STEP).unwrap();
    assert_ne!(before, digest(&app, &[e]));
    app.world_mut()
        .unwrap()
        .resource_mut::<PauseReasonSet>()
        .acquire(PauseReason::UserMenu, owner);
    app.update_with_delta(Duration::ZERO).unwrap();
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(state(&app), PlaybackState::Paused);
    assert_eq!(before, digest(&app, &[e]));
    // A live paused cache differs from the snapshot default. That alone must
    // never trigger transport replacement or invalidate ECS change detection.
    let tick = |app: &App| {
        app.world()
            .entity(e)
            .get_ref::<AudioPlayback>()
            .unwrap()
            .last_changed()
    };
    let unchanged = tick(&app);
    app.world_mut().unwrap().increment_change_tick();
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(tick(&app), unchanged);
}

#[test]
fn virtual_transport_digest_is_identical_across_host_pause_policies() {
    use nara_app::{PauseOwnerId, PauseReason, PauseReasonSet};
    let peer = |paused| {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
            .unwrap();
        let world = app.world_mut().unwrap();
        world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
        let clip = add_tone(world, 173);
        let e = world
            .spawn(AudioPlayer::new(clip).with_virtualization(VoiceVirtualization::Virtualize))
            .id();
        app.step_fixed(STEP).unwrap();
        if paused {
            app.world_mut()
                .unwrap()
                .resource_mut::<PauseReasonSet>()
                .acquire(PauseReason::UserMenu, PauseOwnerId(12));
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().get::<AudioPlayback>(e).unwrap().state(),
            if paused {
                PlaybackState::Paused
            } else {
                PlaybackState::Virtual
            }
        );
        digest(&app, &[e])
    };
    assert_eq!(peer(false), peer(true));
}
#[test]
fn pending_finish_survives_restore_without_retargeting_a_replacement() {
    use nara_ecs::{On, ResMut, Resource};
    #[derive(Default, Resource)]
    struct Notifications(Vec<nara_asset::Handle<AudioClip>>);
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.init_resource::<Notifications>();
    world.add_observer(
        |event: On<AudioFinished>, mut count: ResMut<Notifications>| count.0.push(event.clip),
    );
    let clip = add_tone(world, 5);
    let other = add_tone(world, 100);
    let e = world
        .spawn(AudioPlayer::one_shot(clip).with_virtualization(VoiceVirtualization::Virtualize))
        .id();
    app.step_fixed(STEP).unwrap();
    for _ in 0..2 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    assert_eq!(app.world().resource::<Notifications>().0.len(), 0);
    assert!(app.world().get::<AudioPlayback>(e).unwrap().is_finished());

    let checkpoint = app.capture_fixed_timeline().unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayer>(e)
        .unwrap()
        .clip = other;
    let pending = digest(&app, &[e]);
    app.world_mut()
        .unwrap()
        .run_system_once(nara_audio::reconcile_audio_voices)
        .unwrap();
    assert_ne!(pending, digest(&app, &[e]));
    assert_eq!(app.world().resource::<Notifications>().0, [clip]);
    app.restore_fixed_timeline(&checkpoint).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayer>(e)
        .unwrap()
        .clip = other;
    assert_eq!(pending, digest(&app, &[e]));
    app.step_fixed(STEP).unwrap();
    assert_eq!(app.world().resource::<Notifications>().0, [clip]);
    assert_eq!(app.world().get::<AudioPlayer>(e).unwrap().clip, other);
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayer>(e)
        .unwrap()
        .clip = clip;
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(e)
        .unwrap()
        .play();
    for _ in 0..3 {
        app.step_fixed(STEP).unwrap();
    }
    assert_eq!(app.world().resource::<Notifications>().0, [clip, clip]);
}

#[test]
fn pending_finish_honors_original_policy_and_same_clip_restart() {
    for restart in [false, true] {
        let mut app = App::new();
        app.add_plugin(AudioPlugin::mock()).unwrap();
        let world = app.world_mut().unwrap();
        let clip = add_tone(world, 5);
        let e = world
            .spawn(
                AudioPlayer::new(clip)
                    .with_despawn_on_finish(restart)
                    .with_virtualization(VoiceVirtualization::Virtualize),
            )
            .id();
        app.step_fixed(STEP).unwrap();
        for _ in 0..2 {
            app.step_fixed_simulation(STEP).unwrap();
        }
        let world = app.world_mut().unwrap();
        assert!(world.get::<AudioPlayback>(e).unwrap().is_finished());
        world.get_mut::<AudioPlayer>(e).unwrap().despawn_on_finish = true;
        if restart {
            world.get_mut::<AudioPlayback>(e).unwrap().play();
        }
        world
            .run_system_once(nara_audio::reconcile_audio_voices)
            .unwrap();
        assert!(world.get_entity(e).is_ok());
    }
}

#[test]
fn anonymous_equal_pcm_finishes_have_distinct_frozen_digests() {
    let peer = |second: bool| {
        let mut app = App::new();
        app.add_plugin(AudioPlugin::mock()).unwrap();
        let world = app.world_mut().unwrap();
        let a = add_tone(world, 5);
        let b = add_tone(world, 5);
        let c = add_tone(world, 100);
        let e = world
            .spawn(
                AudioPlayer::one_shot(if second { b } else { a })
                    .with_virtualization(VoiceVirtualization::Virtualize),
            )
            .id();
        app.step_fixed(STEP).unwrap();
        for _ in 0..2 {
            app.step_fixed_simulation(STEP).unwrap();
        }
        assert!(app.world().get::<AudioPlayback>(e).unwrap().is_finished());
        app.world_mut()
            .unwrap()
            .get_mut::<AudioPlayer>(e)
            .unwrap()
            .clip = c;
        digest(&app, &[e])
    };
    assert_eq!(peer(false), peer(false));
    assert_ne!(peer(false), peer(true));
}

#[test]
fn media_pause_resumes_realtime_music_even_without_virtual_slots() {
    use nara_app::{PauseOwnerId, PauseReason, PauseReasonSet};
    for physical in [true, false] {
        let mut app = App::new();
        app.add_plugin(AudioPlugin::mock()).unwrap();
        let world = app.world_mut().unwrap();
        world.resource_mut::<AudioVoiceBudget>().max_physical_voices = usize::from(physical);
        world
            .resource_mut::<AudioMixer>()
            .set_voice_limits(nara_audio::VoiceAdmissionLimits {
                virtual_voices: usize::from(!physical),
                ..Default::default()
            })
            .unwrap();
        let clip = add_tone(world, 173);
        let id = world
            .spawn(
                AudioPlayer::music(clip)
                    .with_clock_mode(AudioClockMode::Realtime)
                    .with_virtualization(VoiceVirtualization::Virtualize),
            )
            .id();
        let phase = |app: &App| {
            app.world()
                .get::<AudioPlayback>(id)
                .unwrap()
                .position()
                .unwrap()
        };
        for _ in 0..2 {
            app.update_with_delta(STEP).unwrap();
        }
        let before = phase(&app);
        let mut reasons = PauseReasonSet::default();
        reasons.acquire(PauseReason::Background, PauseOwnerId(1));
        app.world_mut().unwrap().insert_resource(reasons);
        for _ in 0..3 {
            app.update_with_delta(STEP).unwrap();
            let p = app.world().get::<AudioPlayback>(id).unwrap();
            assert!(p.is_paused() && !p.is_playing());
            assert_eq!(phase(&app), before);
            assert_eq!(
                app.world()
                    .resource::<AudioMixer>()
                    .voice_totals()
                    .voices
                    .virtual_voices,
                0
            );
        }
        app.world_mut()
            .unwrap()
            .insert_resource(PauseReasonSet::default());
        app.update_with_delta(STEP).unwrap();
        assert!(phase(&app) > before);
        assert!(app.world().get::<AudioPlayback>(id).unwrap().is_playing());
    }
}
