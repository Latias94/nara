use std::cell::Cell;

use kira::{Frame, sound::static_sound::StaticSoundData};
use nara_asset::allocate_anonymous_handle;
use nara_core::{Quat, Vec3};
use nara_ecs::bevy_ecs::system::RunSystemOnce;

use crate::{AudioSendId, ReverbSendConfig};

use super::*;

const IMPULSE_DURATION: Duration = Duration::from_millis(1);

#[test]
fn wide_pitch_arithmetic_wraps_and_accumulates_quarter_nanoseconds() {
    let player = AudioPlayer::new(allocate_anonymous_handle().unwrap());
    let mut t = Transport::new(&impulse(), &player);
    t.virtualizes = true;
    t.settings.pitch = 4.0;
    t.settings.looping = true;
    t.duration = Duration::from_millis(173);
    let huge = Duration::from_secs(1 << 62);
    assert!(!t.advance(huge));
    assert_eq!(
        t.position.as_nanos(),
        huge.as_nanos() * 4 % t.duration.as_nanos()
    );
    t.settings.looping = false;
    assert!(t.advance(huge));
    t.settings.pitch = 0.25;
    t.position = Duration::ZERO;
    for i in 1..=8 {
        assert!(!t.advance(Duration::from_nanos(1)));
        assert_eq!(t.position, Duration::from_nanos(i / 4));
    }
}

#[test]
fn fixed_replay_preserves_live_handle_and_unchanged_checkpoint_ticks() {
    use nara_ecs::bevy_ecs::change_detection::DetectChanges;
    let mut app = nara_app::App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, impulse());
    let e = world
        .spawn(
            AudioPlayer::new(clip)
                .with_looping(true)
                .with_virtualization(VoiceVirtualization::Virtualize),
        )
        .id();
    let step = Duration::from_micros(100);
    app.step_fixed(step).unwrap();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let ticks = |world: &World| {
        let row = world.entity(e);
        (
            row.get_ref::<AudioPlayer>().unwrap().last_changed(),
            row.get_ref::<AudioPlayback>().unwrap().last_changed(),
            world.resource_ref::<DopplerHistory>().last_changed(),
        )
    };
    let before = ticks(app.world());
    let weak = app
        .world()
        .get::<AudioPlayback>(e)
        .unwrap()
        .voice
        .clone()
        .unwrap();
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(ticks(app.world()), before);
    assert!(
        weak.ptr_eq(
            app.world()
                .get::<AudioPlayback>(e)
                .unwrap()
                .voice
                .as_ref()
                .unwrap()
        )
    );
    let world = app.world_mut().unwrap();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
    world.get_mut::<AudioPlayer>(e).unwrap().volume = 0.25;
    world.get_mut::<AudioPlayback>(e).unwrap().pause();
    world.get_mut::<AudioPlayback>(e).unwrap().seek(step * 5);
    app.step_fixed_simulation(step).unwrap();
    let p = app.world().get::<AudioPlayback>(e).unwrap();
    assert!(p.is_paused());
    assert_eq!(p.position(), Some(step * 5));
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(e)
        .unwrap()
        .resume();
    app.step_fixed_simulation(step).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(e)
        .unwrap()
        .stop_with_fade(step * 4);
    app.step_fixed_simulation(step).unwrap();
    {
        let live = weak.upgrade().unwrap();
        let v = live.lock().unwrap();
        assert!(!v.paused && !v.stopping && v.paused_seek.is_none());
        assert_eq!(v.settings.gain, 1.0);
        assert_eq!(v.position(), Duration::ZERO);
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<AudioVoiceBudget>()
        .max_physical_voices = 1;
    app.world_mut()
        .unwrap()
        .run_system_once(reconcile_audio_voices)
        .unwrap();
    let live = weak.upgrade().unwrap();
    let v = live.lock().unwrap();
    assert!(v.stopping);
    assert_eq!(v.settings.gain, 0.25);
}

#[test]
fn signed_silence_has_one_pcm_hash_and_fixed_replay_digest() {
    let mut app = nara_app::App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    let handle = allocate_anonymous_handle().unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(AudioPlayer::new(handle).with_virtualization(VoiceVirtualization::Virtualize))
        .id();
    let mut digest = |clip: &AudioClip| {
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<AudioClip>>()
            .insert(handle, clip.clone());
        let mut bytes = nara_app::FixedBytes::new(&|_| Some(1));
        app.encode_fixed_checkpoints(&[entity], &mut bytes);
        bytes.try_finish().unwrap()
    };
    let pcm = |x| AudioClip::from_mono_f32(48_000, &[x]).unwrap();
    let silence = pcm(0.0);
    let expected = digest(&silence);
    assert_eq!(
        blake3::Hash::from(silence.content_hash()).to_hex().as_str(),
        "65f88973b4c5f929f0b9ab671c2b12abd4976dcb247468004074cd9952c5bd82"
    );
    assert_eq!(
        blake3::hash(&expected).to_hex().as_str(),
        "47ce34778e73425e25606d2ff2b0a2bbc7da1d12d995558ba9d9a19311fd5c4e"
    );
    assert_ne!(expected, digest(&pcm(0.25)));
    let mut faded = [-0.75];
    crate::synth::declick_mono(&mut faded, 48_000, 0.001);
    for sample in [-0.0, -0.5 * 0.0, faded[0]] {
        let clip = pcm(sample);
        assert!(clip.same_content(&silence));
        assert_eq!(clip.content_hash(), silence.content_hash());
        assert_eq!(digest(&clip), expected);
    }
}

#[test]
fn only_gameplay_doppler_history_changes_the_fixed_digest() {
    let mut app = nara_app::App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let e = world
        .spawn((AudioListener3d, GlobalTransform::IDENTITY))
        .id();
    let digest = |app: &nara_app::App| {
        let mut bytes = nara_app::FixedBytes::new(&|_| Some(1));
        app.encode_fixed_checkpoints(&[e], &mut bytes);
        bytes.try_finish().unwrap()
    };
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let initial = digest(&app);
    for mode in [AudioClockMode::Realtime, AudioClockMode::Gameplay] {
        let mut history = app.world_mut().unwrap().resource_mut::<DopplerHistory>();
        let samples = history.for_clock(mode);
        samples.sample(e, Vec3::Z, IMPULSE_DURATION);
        samples.commit();
        assert_eq!(initial == digest(&app), mode == AudioClockMode::Realtime);
    }
    app.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(initial, digest(&app));
}

#[test]
fn root_2d_audio_uses_exact_source_and_listener_poses_without_propagation() {
    for override_listener in [false, true] {
        let mut world = World::new();
        setup_audio(&mut world, AudioMixer::mock().unwrap());
        let clip = allocate_anonymous_handle().unwrap();
        world
            .resource_mut::<Assets<AudioClip>>()
            .insert(clip, impulse());
        let audible_pose = Transform::from_xy(10.0, 0.0);
        let exact = SpatialAffineOverride(audible_pose.affine().as_daffine3());
        let listener = world.spawn(AudioListener2d).id();
        let source = world
            .spawn((
                AudioPlayer::new(clip).with_looping(true),
                SpatialAudio2d::new(1.0, 5.0),
            ))
            .id();
        let (with_override, local_only) = if override_listener {
            (listener, source)
        } else {
            (source, listener)
        };
        world.entity_mut(with_override).insert(exact);
        world.entity_mut(local_only).insert(audible_pose);
        world.run_system_once(update_audio_players).unwrap();
        let voice = world.get::<AudioPlayback>(source).unwrap().live().unwrap();
        let settings = voice.lock().unwrap().settings;
        assert_eq!(settings.gain, 1.0);
        assert_eq!(settings.pan, 0.0);
    }
}

#[test]
fn fixed_audio_pose_bytes_canonicalize_quaternion_sign_and_restore_raw_rotation() {
    let mut app = nara_app::App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    let listener = app.world_mut().unwrap().spawn(AudioListener2d).id();
    let encode = |app: &nara_app::App| {
        let mut bytes = nara_app::FixedBytes::new(&|_| Some(1));
        app.encode_fixed_checkpoints(&[listener], &mut bytes);
        bytes.try_finish()
    };
    for rotation in [
        -Quat::IDENTITY,
        Quat::from_xyzw(-1.0, 0.0, -0.0, 0.0),
        Quat::from_xyzw(0.0, -1.0, -0.0, -0.0),
        Quat::from_xyzw(-0.0, 0.0, -1.0, 0.0),
        Quat::from_xyzw(-0.0, -0.0, -0.0, -0.0),
    ] {
        app.world_mut()
            .unwrap()
            .entity_mut(listener)
            .insert(Transform::from_rotation(rotation));
        let saved = app.capture_fixed_timeline().unwrap();
        let previous = encode(&app).unwrap();
        app.world_mut()
            .unwrap()
            .entity_mut(listener)
            .insert(Transform::from_rotation(-rotation));
        assert_eq!(encode(&app).unwrap(), previous);
        app.world_mut()
            .unwrap()
            .entity_mut(listener)
            .insert(Transform::from_rotation(Quat::from_rotation_y(0.7)));
        app.restore_fixed_timeline(&saved).unwrap();
        let restored = app.world().get::<Transform>(listener).unwrap().rotation;
        assert_eq!(
            restored.to_array().map(f32::to_bits),
            rotation.to_array().map(f32::to_bits)
        );
    }
    app.world_mut()
        .unwrap()
        .entity_mut(listener)
        .insert(Transform::from_rotation(Quat::from_xyzw(
            0.0,
            0.0,
            f32::NAN,
            1.0,
        )));
    assert!(matches!(
        encode(&app),
        Err(nara_app::FixedDigestError::NonFinite)
    ));
}

#[test]
fn direct_renderer_completion_without_any_reported_delta_does_not_restart() {
    let mut world = World::new();
    setup_audio(&mut world, AudioMixer::mock().unwrap());
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, impulse());
    let e = world
        .spawn(AudioPlayer::new(clip).with_virtualization(VoiceVirtualization::Virtualize))
        .id();
    world.run_system_once(update_audio_players).unwrap();
    let mut mixer = world.resource_mut::<AudioMixer>();
    mixer.advance_clock(IMPULSE_DURATION * 3, AudioClockMode::Gameplay);
    assert_eq!(mixer.master_meter().rendered_frame, 0);
    mixer.advance_clock(IMPULSE_DURATION * 3, AudioClockMode::Realtime);
    for _ in 0..2 {
        world.run_system_once(update_audio_players).unwrap();
        assert!(world.get::<AudioPlayback>(e).unwrap().is_finished());
        assert_eq!(world.resource::<AudioVoiceDiagnostics>().physical_voices, 0);
    }
}

fn impulse() -> AudioClip {
    let mut frames = [Frame::ZERO; 48];
    frames[0] = Frame::from_mono(0.5);
    AudioClip::from_data(StaticSoundData {
        sample_rate: 48_000,
        frames: frames.into(),
        settings: Default::default(),
        slice: None,
    })
}

#[test]
fn promotion_seeks_kira_to_the_wrapped_mock_clock_phase() {
    let mut world = World::new();
    setup_audio(&mut world, AudioMixer::mock().unwrap());
    let clip = allocate_anonymous_handle().unwrap();
    world.resource_mut::<Assets<AudioClip>>().insert(
        clip,
        AudioClip::from_data(StaticSoundData {
            sample_rate: 48000,
            frames: vec![Frame::from_mono(0.5); 4800].into(),
            settings: Default::default(),
            slice: None,
        }),
    );
    let emitter = world
        .spawn(
            AudioPlayer::new(clip)
                .with_looping(true)
                .with_virtualization(VoiceVirtualization::Virtualize),
        )
        .id();
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 0;
    world.run_system_once(update_audio_players).unwrap();
    assert!(world.get::<AudioPlayback>(emitter).unwrap().voice.is_none());
    world
        .resource_mut::<AudioMixer>()
        .advance_mock(Duration::from_millis(243));
    world.resource_mut::<AudioVoiceBudget>().max_physical_voices = 1;
    world.run_system_once(update_audio_players).unwrap();
    world
        .resource_mut::<AudioMixer>()
        .advance_mock(Duration::from_millis(10));
    let voice = world.get::<AudioPlayback>(emitter).unwrap().live().unwrap();
    let voice = voice.lock().unwrap();
    assert_eq!(voice.settings.fade_in, Duration::from_millis(5));
    assert_eq!(voice.settings.start, Duration::from_millis(43));
    assert!(voice.position().abs_diff(Duration::from_millis(53)) < Duration::from_millis(1));
    assert!(world.resource::<AudioMixer>().meter_snapshot()[&AudioBusId::SFX].peak_left > 0.4);
}

#[test]
fn clip_bank_plays_on_its_configured_bus_and_reports_lifecycle() {
    use crate::{AudioClipBank, OneShotOptions, SpatialAudio2d};

    let clip = allocate_anonymous_handle().unwrap();
    let mut clips = Assets::default();
    clips.insert(clip, impulse());
    let bus = AudioBusId::from("footsteps");
    let mut bank = AudioClipBank::new([clip])
        .with_bus("footsteps")
        .with_pitch_range(1.25, 1.25)
        .with_volume_range(0.5, 0.5);
    assert_eq!(AudioClipBank::default().bus, AudioBusId::SFX);
    assert_eq!(
        bank.select().unwrap(),
        Some((
            clip,
            OneShotOptions::default()
                .with_bus(bus.clone())
                .with_pitch(1.25)
                .with_volume(0.5)
        ))
    );
    let mut mixer = AudioMixer::mock().unwrap();
    mixer.add_bus(bus.clone()).unwrap();
    let shot = bank.play_one_shot(&mut mixer, &clips).unwrap().unwrap();
    assert!(shot.is_playing());
    mixer.pause_bus(&bus).unwrap();
    assert!(shot.is_paused());
    assert!(!shot.is_finished());
    mixer.resume_bus(&bus).unwrap();
    mixer.advance_mock(Duration::from_millis(10));
    assert!(shot.is_finished(), "{shot:?}");

    let music = AudioPlayer::music(clip).with_despawn_on_finish(true);
    assert_eq!(music.bus, AudioBusId::BGM);
    assert!(music.looping && music.despawn_on_finish);
    assert_eq!(
        SpatialAudio2d::default()
            .with_max_distance(20.0)
            .max_distance,
        20.0
    );
}

fn room_mixer() -> AudioMixer {
    let mut mixer = AudioMixer::mock().unwrap();
    mixer
        .add_reverb_send(
            AudioSendId::new("room"),
            ReverbSendConfig {
                feedback: 0.0,
                ..Default::default()
            },
        )
        .unwrap();
    mixer
}

fn room_zone() -> AudioReverbZone3d {
    AudioReverbZone3d {
        send_track: "room".into(),
        wet_level: 1.0,
        ..Default::default()
    }
}

#[test]
fn player_builders_compose_with_existing_controls() {
    let clip = allocate_anonymous_handle().unwrap();
    let player = AudioPlayer::one_shot(clip)
        .with_volume(0.5)
        .with_looping(true)
        .with_pitch(1.25)
        .with_bus(AudioBusId::VOICE)
        .with_autoplay(false)
        .with_clock_mode(AudioClockMode::Realtime)
        .with_priority(7);

    assert_eq!(player.clip, clip);
    assert_eq!(player.bus, AudioBusId::VOICE);
    assert_eq!(player.volume, 0.5);
    assert!(player.looping);
    assert_eq!(player.pitch, 1.25);
    assert!(!player.autoplay);
    assert!(player.despawn_on_finish);
    assert_eq!(player.clock_mode, AudioClockMode::Realtime);
    assert_eq!(player.priority, 7);
}

#[test]
fn repeated_origin_changes_preserve_pitch_attenuation_and_reverb_on_both_clocks() {
    use nara_app::{App, FixedTime};
    use nara_scene::{
        FloatingOrigin3d, WorldOriginOffset3d,
        spatial::{SpatialPlugin, Transform},
    };

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, crate::AudioPlugin::mock()))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(room_mixer());
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, impulse());
    let anchor = world.spawn(FloatingOrigin3d).id();
    world.spawn((
        AudioListener3d,
        Transform::from_xyz(50_000.0, 0.0, 0.0),
        AudioVelocity3d(Vec3::ZERO),
    ));
    world.spawn((room_zone(), Transform::from_xyz(50_003.0, 0.0, 0.0)));
    let players = [AudioClockMode::Gameplay, AudioClockMode::Realtime].map(|clock| {
        world
            .spawn((
                AudioPlayer {
                    looping: true,
                    ..AudioPlayer::new(clip).with_clock_mode(clock)
                },
                SpatialAudio3d {
                    doppler_factor: 1.0,
                    ..Default::default()
                },
                Transform::from_xyz(50_004.0, 0.0, 0.0),
            ))
            .id()
    });
    let step = FixedTime::DEFAULT_TIMESTEP;
    let settings = |app: &App, entity| {
        app.world()
            .get::<AudioPlayback>(entity)
            .unwrap()
            .live()
            .unwrap()
            .lock()
            .unwrap()
            .settings
    };
    app.update_with_delta(step).unwrap();
    let initial = players.map(|entity| settings(&app, entity));
    for voice in initial {
        assert_eq!(voice.pitch, 1.0);
        assert!((voice.gain - 2.0 / 3.0).abs() < 1e-6);
        assert!(voice.spatial_sends != SpatialSendLevels::default());
    }
    for delta in [10_000.0, 15_000.0, 25_000.0] {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(anchor)
            .unwrap()
            .translation
            .x = delta;
        app.update_with_delta(step).unwrap();
        for (player, before) in players.into_iter().zip(initial) {
            let after = settings(&app, player);
            assert_eq!(after.pitch, before.pitch);
            assert_eq!(after.pan, before.pan);
            assert_eq!(after.gain, before.gain);
            assert!(after.spatial_sends == before.spatial_sends);
        }
    }
    assert_eq!(
        app.world()
            .resource::<WorldOriginOffset3d>()
            .accumulated_offset,
        [50_000.0, 0.0, 0.0]
    );
    // Real movement still changes pitch, so uniform rebases cannot pass by disabling Doppler.
    for player in players {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(player)
            .unwrap()
            .translation
            .x -= 0.5;
    }
    app.update_with_delta(step).unwrap();
    for player in players {
        assert!(settings(&app, player).pitch > 1.05);
    }
}

#[test]
fn one_millisecond_impulse_enters_the_zone_return_at_full_wet_gain() {
    let tail_peak = |use_zone: bool| {
        let mut world = World::new();
        let mut mixer = room_mixer();
        if !use_zone {
            mixer
                .set_bus_send_level(
                    &AudioBusId::SFX,
                    &AudioSendId::new("room"),
                    1.0,
                    Duration::ZERO,
                )
                .unwrap();
        }
        setup_audio(&mut world, mixer);
        let clip = allocate_anonymous_handle().unwrap();
        world
            .resource_mut::<Assets<AudioClip>>()
            .insert(clip, impulse());
        let emitter = world.spawn(AudioPlayer::new(clip)).id();
        if use_zone {
            world.spawn((AudioListener3d, GlobalTransform::IDENTITY));
            world.spawn((
                room_zone(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ));
            world
                .entity_mut(emitter)
                .insert((SpatialAudio3d::default(), GlobalTransform::IDENTITY));
        }
        world.run_system_once(update_audio_players).unwrap();
        let mut mixer = world.resource_mut::<AudioMixer>();
        mixer.advance_mock(IMPULSE_DURATION);
        assert!(mixer.meter_snapshot()[&AudioBusId::SFX].peak_left > 0.25);
        (1..80)
            .map(|_| {
                mixer.advance_mock(IMPULSE_DURATION);
                mixer.meter_snapshot()[&AudioBusId::MASTER].peak_left
            })
            .fold(0.0, f32::max)
    };

    let reference = tail_peak(false);
    let spatial = tail_peak(true);
    assert!(reference > 0.001);
    assert!(
        (spatial - reference).abs() < 1e-6,
        "spatial {spatial}, reference {reference}"
    );
}

#[test]
fn idle_and_finished_players_skip_zone_scans_and_send_updates() {
    let mut mixer = room_mixer();
    let mut clips = Assets::default();
    let clip = allocate_anonymous_handle().unwrap();
    let player = AudioPlayer {
        autoplay: false,
        ..AudioPlayer::new(clip)
    };
    let mut playback = AudioPlayback::default();
    let zone = room_zone();
    let pose = GlobalTransform::IDENTITY;
    let listener = ListenerPose3d::from_global(&pose, None).unwrap();
    let tick = || budget::Tick {
        product: None,
        delta: Duration::ZERO,
        virtualizes: false,
        direct: true,
    };
    let scans = Cell::new(0);
    let settings = |mixer: &AudioMixer, _started: bool| {
        let zone = std::iter::once((&zone, &pose, &InheritedVisibility::VISIBLE))
            .inspect(|_| scans.set(scans.get() + 1));
        let mut zones = Vec::new();
        resolve_reverb_zones(mixer, zone, listener, &mut zones);
        player.voice_settings(
            SpatialMix::CENTER,
            AudioOcclusion::default(),
            None,
            reverb_sends(&zones, Vec3::ZERO),
        )
    };

    playback.prepare(&player, settings, &clips, None, &mixer, tick());
    assert_eq!(playback.state(), PlaybackState::Idle);
    assert_eq!(scans.get(), 0);

    playback.play();
    playback.prepare(&player, settings, &clips, None, &mixer, tick());
    assert_eq!(playback.state(), PlaybackState::WaitingForClip);
    assert_eq!(scans.get(), 0);
    clips.insert(clip, impulse());
    playback.prepare(&player, settings, &clips, None, &mixer, tick());
    let _live = playback.materialize(&mut mixer).unwrap();
    assert_eq!(playback.state(), PlaybackState::Playing);
    assert!(playback.is_playing());
    assert_eq!(scans.get(), 1);
    mixer.advance_mock(Duration::from_millis(2));

    let end = playback.prepare(&player, settings, &clips, None, &mixer, tick());
    assert!(matches!(end, Some(PlaybackEnd::Natural)));
    assert_eq!(playback.state(), PlaybackState::Finished);
    assert!(playback.is_finished());
    playback.prepare(&player, settings, &clips, None, &mixer, tick());
    assert_eq!(scans.get(), 1);
}

#[test]
fn restoring_identical_nan_audio_settings_preserves_the_player_tick() {
    use nara_ecs::bevy_ecs::change_detection::DetectChanges;

    let mut app = nara_app::App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, impulse());
    let mut player = AudioPlayer::new(clip).with_virtualization(VoiceVirtualization::Virtualize);
    player.volume = f32::NAN;
    player.pitch = f32::NAN;
    let owner = world.spawn(player).id();
    let tick = |world: &World| {
        world
            .entity(owner)
            .get_ref::<AudioPlayer>()
            .unwrap()
            .last_changed()
    };
    let saved = app.capture_fixed_timeline().unwrap();
    let before = tick(app.world());
    app.world_mut().unwrap().increment_change_tick();
    app.restore_fixed_timeline(&saved).unwrap();
    assert_eq!(tick(app.world()), before);
}

#[test]
fn changed_playback_seeks_the_same_physical_voice_after_rollback() {
    let mut app = nara_app::App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, impulse());
    let entity = world
        .spawn(
            AudioPlayer::new(clip)
                .with_looping(true)
                .with_virtualization(VoiceVirtualization::Virtualize),
        )
        .id();
    let step = Duration::from_micros(100);
    app.step_fixed(step).unwrap();
    let playback = app.world().get::<AudioPlayback>(entity).unwrap();
    let voice = playback.voice.clone().unwrap();
    let before = playback.position();
    let saved = app.capture_fixed_timeline().unwrap();
    app.step_fixed_simulation(step).unwrap();
    assert_ne!(
        app.world().get::<AudioPlayback>(entity).unwrap().position(),
        before
    );
    app.restore_fixed_timeline(&saved).unwrap();
    let playback = app.world().get::<AudioPlayback>(entity).unwrap();
    assert_eq!(playback.position(), before);
    assert!(playback.residency == Residency::Physical);
    assert!(playback.resync);
    assert!(voice.ptr_eq(playback.voice.as_ref().unwrap()));
    app.world_mut()
        .unwrap()
        .run_system_once(reconcile_audio_voices)
        .unwrap();
    let playback = app.world().get::<AudioPlayback>(entity).unwrap();
    assert!(!playback.resync);
    assert!(voice.ptr_eq(playback.voice.as_ref().unwrap()));
}

#[test]
fn paused_stop_fade_holds_the_physical_transport_until_resume() {
    let mut world = World::new();
    setup_audio(&mut world, AudioMixer::mock().unwrap());
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, impulse());
    let entity = world
        .spawn(
            AudioPlayer::new(clip)
                .with_looping(true)
                .with_virtualization(VoiceVirtualization::Kill),
        )
        .id();
    let tick = |world: &mut World, ms| {
        world.run_system_once(update_audio_players).unwrap();
        world
            .resource_mut::<AudioMixer>()
            .advance_mock(Duration::from_millis(ms));
    };
    tick(&mut world, 1);
    world
        .get_mut::<AudioPlayback>(entity)
        .unwrap()
        .stop_with_fade(Duration::from_millis(20));
    tick(&mut world, 4);
    world.get_mut::<AudioPlayback>(entity).unwrap().pause();
    tick(&mut world, 40);
    tick(&mut world, 1);
    let p = world.get::<AudioPlayback>(entity).unwrap();
    assert!(p.is_paused());
    assert!(p.live().unwrap().lock().unwrap().routed.is_paused());
    world.get_mut::<AudioPlayback>(entity).unwrap().resume();
    tick(&mut world, 24);
    tick(&mut world, 1);
    assert_eq!(
        world.get::<AudioPlayback>(entity).unwrap().state(),
        PlaybackState::Stopped
    );
}

#[test]
fn rollback_finalize_evicts_stale_acoustic_cache_high_for_restored_entities() {
    let mut app = nara_app::App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, impulse());
    let gameplay = world
        .spawn((
            AudioPlayer::new(clip).with_looping(true),
            SpatialAudio3d::default(),
            AudioOcclusion3d::default(),
        ))
        .id();
    let probe = world
        .spawn((SpatialAudio3d::default(), AudioOcclusion3d::default()))
        .id();
    let realtime = world
        .spawn((
            AudioPlayer::new(clip)
                .with_looping(true)
                .with_clock_mode(AudioClockMode::Realtime),
            SpatialAudio3d::default(),
            AudioOcclusion3d::default(),
        ))
        .id();
    let checkpoint = app.capture_fixed_timeline().unwrap();

    let world = app.world_mut().unwrap();
    let mut cache = world.resource_mut::<crate::acoustics::AcousticCache>();
    cache.high.insert(gameplay, 0.7);
    cache.high.insert(probe, 0.6);
    cache.high.insert(realtime, 0.8);

    app.restore_fixed_timeline(&checkpoint).unwrap();
    let cache = app.world().resource::<crate::acoustics::AcousticCache>();
    assert!(!cache.high.contains_key(&gameplay));
    assert!(!cache.high.contains_key(&probe));
    assert_eq!(cache.high.get(&realtime), Some(&0.8));
}

#[test]
fn rollback_finalize_retains_only_live_untouched_realtime_acoustic_cache_entries() {
    use nara_ecs::bevy_ecs::change_detection::DetectChanges;

    let mut app = nara_app::App::new();
    app.add_plugin(crate::AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, impulse());

    let gameplay = world
        .spawn((
            AudioPlayer::new(clip).with_looping(true),
            SpatialAudio3d::default(),
            AudioOcclusion3d::default(),
        ))
        .id();
    let checkpoint_probe = world
        .spawn((SpatialAudio3d::default(), AudioOcclusion3d::default()))
        .id();
    let probe_turned_realtime = world
        .spawn((SpatialAudio3d::default(), AudioOcclusion3d::default()))
        .id();
    let realtime_turned_gameplay = world
        .spawn((
            AudioPlayer::new(clip)
                .with_looping(true)
                .with_clock_mode(AudioClockMode::Realtime),
            SpatialAudio3d::default(),
            AudioOcclusion3d::default(),
        ))
        .id();
    let untouched_realtime = world
        .spawn((
            AudioPlayer::new(clip)
                .with_looping(true)
                .with_clock_mode(AudioClockMode::Realtime),
            SpatialAudio3d::default(),
            AudioOcclusion3d::default(),
        ))
        .id();
    let checkpoint = app.capture_fixed_timeline().unwrap();

    let world = app.world_mut().unwrap();
    let post_sfx = world
        .spawn((
            AudioPlayer::new(clip),
            SpatialAudio3d::default(),
            AudioOcclusion3d::default(),
        ))
        .id();
    let post_kill = world
        .spawn((
            AudioPlayer::new(clip)
                .with_looping(true)
                .with_virtualization(VoiceVirtualization::Kill),
            SpatialAudio3d::default(),
            AudioOcclusion3d::default(),
        ))
        .id();
    let post_probe = world
        .spawn((SpatialAudio3d::default(), AudioOcclusion3d::default()))
        .id();
    let despawned = world
        .spawn((
            AudioPlayer::new(clip).with_clock_mode(AudioClockMode::Realtime),
            SpatialAudio3d::default(),
            AudioOcclusion3d::default(),
        ))
        .id();
    assert!(world.despawn(despawned));
    world
        .entity_mut(probe_turned_realtime)
        .insert(AudioPlayer::new(clip).with_clock_mode(AudioClockMode::Realtime));
    world
        .get_mut::<AudioPlayer>(realtime_turned_gameplay)
        .unwrap()
        .clock_mode = AudioClockMode::Gameplay;

    {
        let mut cache = world.resource_mut::<crate::acoustics::AcousticCache>();
        for (entity, value) in [
            (gameplay, 0.7),
            (checkpoint_probe, 0.6),
            (probe_turned_realtime, 0.55),
            (realtime_turned_gameplay, 0.5),
            (post_sfx, 0.45),
            (post_kill, 0.4),
            (post_probe, 0.35),
            (despawned, 0.3),
            (untouched_realtime, 0.8),
        ] {
            cache.high.insert(entity, value);
        }
    }

    app.restore_fixed_timeline(&checkpoint).unwrap();
    let world = app.world();
    assert!(world.get::<AudioOcclusion3d>(post_probe).is_none());
    let cache = world.resource::<crate::acoustics::AcousticCache>();
    assert_eq!(cache.high.len(), 1);
    assert_eq!(cache.high.get(&untouched_realtime), Some(&0.8));
    for evicted in [
        gameplay,
        checkpoint_probe,
        probe_turned_realtime,
        realtime_turned_gameplay,
        post_sfx,
        post_kill,
        post_probe,
        despawned,
    ] {
        assert!(
            !cache.high.contains_key(&evicted),
            "expected {evicted:?} to be evicted from AcousticCache::high"
        );
    }

    // Restoring again when only live untouched Realtime entries remain does not dirty AcousticCache.
    let before = world
        .resource_ref::<crate::acoustics::AcousticCache>()
        .last_changed();
    app.world_mut().unwrap().increment_change_tick();
    app.restore_fixed_timeline(&checkpoint).unwrap();
    let after = app
        .world()
        .resource_ref::<crate::acoustics::AcousticCache>()
        .last_changed();
    assert_eq!(after, before);
}
