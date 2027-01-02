use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use nara_app::{
    App, CoreStage, FixedUpdateSet, RuntimeControl, RuntimeControlRequestResult, RuntimeInstance,
    RuntimeState, RuntimeTimeSettings, VirtualTime,
};
use nara_asset::{
    AssetAppExt, AssetEvents, AssetPlugin, AssetReferenceDemand, AssetStates, Assets, Handle,
    NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource, allocate_anonymous_handle,
    load_asset_sync, source::asset_id_path,
};
use nara_audio::{
    AttenuationModel, AudioAttenuation, AudioBusId, AudioBusMeter, AudioClip, AudioClipBank,
    AudioClipError, AudioClipSource, AudioClockMode, AudioCone3d, AudioError, AudioFinished,
    AudioListener2d, AudioListener3d, AudioMixer, AudioOcclusion, AudioOcclusion3d, AudioOutput,
    AudioPlayback, AudioPlayer, AudioPlugin, AudioReverbZone3d, AudioSendId, AudioSpatialSet,
    BusDucking, OneShotOptions, PlaybackState, ReverbSendConfig, SpatialAudio2d, SpatialAudio3d,
    builtin_audio_schemas, cook_audio, select_audio_listener_3d, setup_audio, update_audio_players,
};
use nara_core::{AssetId, Quat, Vec2, Vec3, vfs::MemoryAssetSource};
use nara_ecs::{
    DetectChanges, Disabled, Entity, IntoScheduleConfigs, Mut, On, Query, ResMut, Resource,
    Schedule, World,
};
use nara_reflect::{ComponentValue, ComponentValueShape, Schema};
use nara_scene::spatial::{
    ChildOf, GlobalTransform, InheritedVisibility, SpatialPlugin, SpatialSet, Transform,
};

const CLIP_ID: &str = "0193a100-1111-7000-8000-000000000001";
const STEP: Duration = Duration::from_millis(20);

// Bound asynchronous asset polling even on hosts without a native monotonic clock.
#[cfg(not(target_arch = "wasm32"))]
fn poll_budget() -> impl FnMut() -> bool {
    let start = Instant::now();
    move || start.elapsed() < Duration::from_secs(5)
}

#[cfg(target_arch = "wasm32")]
fn poll_budget() -> impl FnMut() -> bool {
    let mut remaining = 0..250;
    move || remaining.next().is_some()
}

#[test]
fn authored_sources_hydrate_and_use_the_existing_transport() {
    let clip_id = CLIP_ID.parse().unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let cooked = cook_audio(&tone_wav(200)).unwrap();
    install_clip_source(&mut app, clip_id, RuntimeAssetMode::Cooked, &cooked);

    let schema = AudioClipSource::type_schema().unwrap();
    assert_eq!(schema.id().as_str(), "nara.AudioClipSource");
    let clip_field = schema
        .fields()
        .iter()
        .find(|field| field.id().as_str() == "clip")
        .unwrap();
    assert_eq!(
        clip_field.shape(),
        &ComponentValueShape::stable_asset_ref(AssetReferenceDemand::Immediate)
    );
    let component = ComponentValue::map([("clip", ComponentValue::AssetReference(clip_id))]);
    let authored = AudioClipSource::decode_component((&component).into()).unwrap();
    assert_eq!(authored.bus, "sfx");
    assert_eq!(authored.volume, 1.0);
    assert!(authored.autoplay);
    assert_eq!(
        AudioClipSource::decode_postcard(&authored.encode_postcard().unwrap()).unwrap(),
        authored
    );

    let world = app.world_mut().unwrap();
    world.spawn(AudioListener2d);
    let autoplay = world
        .spawn((
            AudioClipSource {
                bus: "bgm".to_owned(),
                volume: 0.75,
                looping: true,
                spatial: true,
                ..authored.clone()
            },
            Transform::from_xy(5.0, 0.0),
        ))
        .id();
    let manual = world
        .spawn(AudioClipSource {
            autoplay: false,
            ..authored
        })
        .id();
    let spatial = SpatialAudio2d {
        min_distance: 2.0,
        max_distance: 30.0,
    };
    world.entity_mut(manual).insert(spatial);
    assert_eq!(state(world, manual), PlaybackState::Idle);

    app.step_fixed(STEP).unwrap();
    let player = app.world().get::<AudioPlayer>(autoplay).unwrap();
    assert_eq!(player.bus, AudioBusId::BGM);
    assert_eq!(player.volume, 0.75);
    assert!(player.looping);
    assert!(app.world().get::<SpatialAudio2d>(autoplay).is_some());
    assert_eq!(app.world().get::<SpatialAudio2d>(manual), Some(&spatial));
    assert_eq!(state(app.world(), autoplay), PlaybackState::WaitingForClip);
    assert_eq!(state(app.world(), manual), PlaybackState::Idle);

    let handle = player.clip;
    assert_eq!(
        load_asset_sync::<AudioClip>(app.world_mut().unwrap(), clip_id).unwrap(),
        handle
    );
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), autoplay), PlaybackState::Playing);
    assert_eq!(state(app.world(), manual), PlaybackState::Idle);
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(manual)
        .unwrap()
        .play();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), manual), PlaybackState::Playing);
    let bgm = meter(app.world(), &AudioBusId::BGM);
    assert!(bgm.peak_left > 0.0 && bgm.peak_right > bgm.peak_left);

    app.world_mut()
        .unwrap()
        .entity_mut(autoplay)
        .remove::<AudioClipSource>();
    app.step_fixed(STEP).unwrap();
    assert!(app.world().get::<AudioPlayer>(autoplay).is_none());
    assert!(app.world().get::<SpatialAudio2d>(autoplay).is_none());
    assert_silent(meter(app.world(), &AudioBusId::BGM));
}

#[test]
fn authored_autoplay_recovers_from_request_and_decode_failures_after_remounts() {
    let clip_id = CLIP_ID.parse().unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        MemoryAssetSource::new(),
        [(clip_id, NpakEntryKind::Raw)],
    ))
    .unwrap();
    let source = AudioClipSource {
        clip: clip_id,
        bus: "sfx".to_owned(),
        volume: 1.0,
        looping: true,
        autoplay: true,
        spatial: false,
    };
    let entity = app.world_mut().unwrap().spawn(source.clone()).id();

    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Failed);
    assert!(app.world().get::<AudioPlayer>(entity).is_none());
    let failure_tick = app
        .world()
        .entity(entity)
        .get_ref::<AudioPlayback>()
        .unwrap()
        .last_changed();
    for _ in 0..3 {
        app.step_fixed(STEP).unwrap();
    }
    assert_eq!(
        app.world()
            .entity(entity)
            .get_ref::<AudioPlayback>()
            .unwrap()
            .last_changed(),
        failure_tick
    );

    let cooked = cook_audio(&tone_wav(200)).unwrap();
    app.world_mut().unwrap().entity_mut(entity).insert(Disabled);
    install_clip_source(
        &mut app,
        clip_id,
        RuntimeAssetMode::Cooked,
        &cooked[..cooked.len() - 1],
    );
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>();
    let stopped = app.world_mut().unwrap().spawn(source).id();
    app.step_fixed(STEP).unwrap();
    let handle = app.world().get::<AudioPlayer>(entity).unwrap().clip;
    assert_eq!(state(app.world(), entity), PlaybackState::WaitingForClip);
    assert!(load_asset_sync::<AudioClip>(app.world_mut().unwrap(), clip_id).is_err());
    app.step_fixed(STEP).unwrap();
    let playback = app.world().get::<AudioPlayback>(entity).unwrap();
    assert_eq!(playback.state(), PlaybackState::Failed);
    assert!(matches!(
        playback.error(),
        Some(AudioError::ClipLoadFailed(_))
    ));

    install_clip_source(&mut app, clip_id, RuntimeAssetMode::Cooked, &cooked);
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(stopped)
        .unwrap()
        .stop();
    let mut can_poll = poll_budget();
    while state(app.world(), entity) != PlaybackState::Playing {
        assert!(can_poll(), "the remounted clip did not play");
        app.update_with_delta(Duration::ZERO).unwrap();
        app.step_fixed(STEP).unwrap();
        std::thread::yield_now();
    }
    assert_eq!(app.world().get::<AudioPlayer>(entity).unwrap().clip, handle);
    assert_eq!(state(app.world(), stopped), PlaybackState::Stopped);
}

#[test]
fn same_clip_request_error_observes_pending_play_and_stop() {
    let clip = CLIP_ID.parse().unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AudioPlugin::mock())).unwrap();
    let bytes = tone_wav(200);
    install_clip_source(&mut app, clip, RuntimeAssetMode::Source, &bytes);
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<AudioClip>(world, clip).unwrap();
    let authored = AudioClipSource {
        clip,
        bus: "sfx".to_owned(),
        volume: 1.0,
        looping: true,
        autoplay: true,
        spatial: false,
    };
    let play = world
        .spawn(AudioClipSource {
            autoplay: false,
            ..authored.clone()
        })
        .id();
    let stop = world.spawn(authored).id();
    world.get_mut::<AudioPlayback>(play).unwrap().stop();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), play), PlaybackState::Stopped);
    assert_eq!(state(app.world(), stop), PlaybackState::Playing);

    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource_mut::<Assets<AudioClip>>()
            .remove(handle)
            .is_some()
    );
    world.get_mut::<AudioPlayback>(play).unwrap().play();
    world.get_mut::<AudioPlayback>(stop).unwrap().stop();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        MemoryAssetSource::new(),
        [(clip, NpakEntryKind::Raw)],
    ))
    .unwrap();
    app.step_fixed(STEP).unwrap();
    let playback = app.world().get::<AudioPlayback>(play).unwrap();
    assert_eq!(playback.state(), PlaybackState::Failed);
    assert!(matches!(
        playback.error(),
        Some(AudioError::ClipLoadFailed(_))
    ));
    let playback = app.world().get::<AudioPlayback>(stop).unwrap();
    assert_eq!(playback.state(), PlaybackState::Stopped);
    assert!(playback.error().is_none());

    install_clip_source(&mut app, clip, RuntimeAssetMode::Source, &bytes);
    let mut can_poll = poll_budget();
    while state(app.world(), play) != PlaybackState::Playing {
        assert!(can_poll(), "the pending play did not recover");
        app.step_fixed(STEP).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
    assert_eq!(app.world().get::<AudioPlayer>(play).unwrap().clip, handle);
    assert_eq!(state(app.world(), stop), PlaybackState::Stopped);
}

#[test]
fn rejecting_a_clip_switch_allows_the_previous_manual_clip_to_be_selected_again() {
    let clip_id = CLIP_ID.parse().unwrap();
    let bad_id = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AudioPlugin::mock())).unwrap();
    let mut source = MemoryAssetSource::new();
    source
        .insert(&asset_id_path(clip_id), tone_wav(200))
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Source,
        source,
        [
            (clip_id, NpakEntryKind::Audio),
            (bad_id, NpakEntryKind::Raw),
        ],
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    load_asset_sync::<AudioClip>(world, clip_id).unwrap();
    let entity = world
        .spawn(AudioClipSource {
            clip: clip_id,
            bus: "sfx".to_owned(),
            volume: 1.0,
            looping: true,
            autoplay: false,
            spatial: false,
        })
        .id();

    world.get_mut::<AudioPlayback>(entity).unwrap().play();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Playing);
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(entity)
        .unwrap()
        .pause();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Paused);

    let world = app.world_mut().unwrap();
    world.get_mut::<AudioClipSource>(entity).unwrap().clip = bad_id;
    world.get_mut::<AudioPlayback>(entity).unwrap().play();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Failed);
    app.world_mut()
        .unwrap()
        .get_mut::<AudioClipSource>(entity)
        .unwrap()
        .clip = clip_id;
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Idle);

    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(entity)
        .unwrap()
        .play();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Playing);
}

#[test]
fn authored_autoplay_retries_corrected_settings_and_respects_manual_transport() {
    let clip_id = CLIP_ID.parse().unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AudioPlugin::mock())).unwrap();
    install_clip_source(&mut app, clip_id, RuntimeAssetMode::Source, &tone_wav(200));
    let world = app.world_mut().unwrap();
    load_asset_sync::<AudioClip>(world, clip_id).unwrap();
    let entity = world
        .spawn(AudioClipSource {
            clip: clip_id,
            bus: "missing-bus".to_owned(),
            volume: 1.0,
            looping: true,
            autoplay: true,
            spatial: false,
        })
        .id();

    app.step_fixed(STEP).unwrap();
    assert!(matches!(
        app.world().get::<AudioPlayback>(entity).unwrap().error(),
        Some(AudioError::UnknownBus(_))
    ));
    {
        let mut source = app
            .world_mut()
            .unwrap()
            .get_mut::<AudioClipSource>(entity)
            .unwrap();
        source.bus = "bgm".to_owned();
        source.volume = 3.0;
    }
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    assert!(matches!(
        app.world().get::<AudioPlayback>(entity).unwrap().error(),
        Some(AudioError::InvalidVolume)
    ));

    {
        let mut source = app
            .world_mut()
            .unwrap()
            .get_mut::<AudioClipSource>(entity)
            .unwrap();
        source.volume = 0.75;
        source.autoplay = false;
    }
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Failed);

    let world = app.world_mut().unwrap();
    world.get_mut::<AudioClipSource>(entity).unwrap().autoplay = true;
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Playing);

    let world = app.world_mut().unwrap();
    world.get_mut::<AudioPlayback>(entity).unwrap().pause();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Paused);
    app.world_mut()
        .unwrap()
        .get_mut::<AudioClipSource>(entity)
        .unwrap()
        .volume = 3.0;
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Failed);
    app.world_mut()
        .unwrap()
        .get_mut::<AudioClipSource>(entity)
        .unwrap()
        .volume = 0.75;
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Paused);
    app.world_mut()
        .unwrap()
        .get_mut::<AudioPlayback>(entity)
        .unwrap()
        .resume();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Playing);

    let world = app.world_mut().unwrap();
    world.get_mut::<AudioPlayback>(entity).unwrap().stop();
    world.get_mut::<AudioClipSource>(entity).unwrap().bus = "sfx".to_owned();
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Stopped);

    let world = app.world_mut().unwrap();
    let handle = world.get::<AudioPlayer>(entity).unwrap().clip;
    world.resource_scope(|world, mut clips: Mut<Assets<AudioClip>>| {
        world.resource_scope(|world, mut states: Mut<AssetStates>| {
            clips
                .remove_with_state(
                    handle,
                    &mut states,
                    &mut world.resource_mut::<AssetEvents>(),
                )
                .unwrap();
        });
    });
    world.get_mut::<AudioPlayback>(entity).unwrap().play();
    let mut can_poll = poll_budget();
    while state(app.world(), entity) != PlaybackState::Playing {
        assert!(can_poll(), "the retired clip did not reload after play");
        app.step_fixed(STEP).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
}

#[test]
fn audio_plugin_loads_source_clips_when_asset_plugin_is_installed_later() {
    let clip_id = CLIP_ID.parse().unwrap();
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    app.add_plugin(AssetPlugin).unwrap();
    install_clip_source(&mut app, clip_id, RuntimeAssetMode::Source, &tone_wav(40));
    app.update_with_delta(Duration::ZERO).unwrap();
    let clip = load_asset_sync::<AudioClip>(app.world_mut().unwrap(), clip_id).unwrap();
    let loaded = app
        .world()
        .resource::<Assets<AudioClip>>()
        .get(clip)
        .unwrap();
    assert_eq!(loaded.duration(), Duration::from_millis(40));
}

#[cfg(feature = "scene-runtime")]
#[test]
fn audio_plugin_registers_clip_source_in_both_scene_plugin_orders() {
    use nara_reflect::{ComponentRegistryPlugin, component_registry};
    use nara_scene::ScenePlugin;

    let registered = |app: &App| {
        component_registry(app.world())
            .unwrap()
            .components()
            .iter()
            .any(|schema| schema.id().as_str() == AudioClipSource::COMPONENT_ID)
    };

    let mut scene_first = App::new();
    scene_first
        .add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    scene_first.add_plugin(AudioPlugin::mock()).unwrap();
    assert!(registered(&scene_first));
    scene_first.update_with_delta(Duration::ZERO).unwrap();

    let mut audio_first = App::new();
    audio_first.add_plugin(AudioPlugin::mock()).unwrap();
    audio_first
        .add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    audio_first.update_with_delta(Duration::ZERO).unwrap();
    assert!(registered(&audio_first));
}

#[test]
fn standalone_audio_plugin_plays_procedural_clips() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 40);
    let entity = world.spawn(AudioPlayer::new(clip)).id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(state(app.world(), entity), PlaybackState::Playing);
}

fn install_clip_source(app: &mut App, id: AssetId, mode: RuntimeAssetMode, bytes: &[u8]) {
    let mut source = MemoryAssetSource::new();
    source.insert(&asset_id_path(id), bytes).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(mode, source))
        .unwrap();
}

#[test]
fn autoplay_waits_for_asset_and_notifies_before_despawn() {
    let (mut world, mut schedule) = runtime();
    let clip = allocate_anonymous_handle().unwrap();
    let entity = world
        .spawn(AudioPlayer {
            despawn_on_finish: true,
            ..AudioPlayer::new(clip)
        })
        .id();

    advance(&mut world, &mut schedule, 100);
    assert_eq!(state(&world, entity), PlaybackState::WaitingForClip);
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(clip, tone(40));
    schedule.run(&mut world);
    assert_eq!(state(&world, entity), PlaybackState::Playing);

    advance(&mut world, &mut schedule, 100);
    assert!(world.get_entity(entity).is_err());
    advance(&mut world, &mut schedule, 100);
    assert_eq!(
        world.resource::<Finished>().0,
        [(entity, clip, PlaybackState::Finished)]
    );
}

#[test]
fn looping_player_can_pause_resume_stop_and_release_its_voice() {
    let (mut world, mut schedule) = runtime();
    let clip = add_tone(&mut world, 20);
    let player = AudioPlayer {
        looping: true,
        autoplay: false,
        despawn_on_finish: true,
        ..AudioPlayer::new(clip)
    };
    let entity = world.spawn(player.clone()).id();
    advance(&mut world, &mut schedule, 100);
    assert_eq!(state(&world, entity), PlaybackState::Idle);

    world.get_mut::<AudioPlayback>(entity).unwrap().play();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 100);
    assert_eq!(state(&world, entity), PlaybackState::Playing);
    assert_level(meter(&world, &AudioBusId::SFX).peak_left, 0.5);

    world.get_mut::<AudioPlayback>(entity).unwrap().pause();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 20);
    assert_eq!(state(&world, entity), PlaybackState::Paused);
    assert_silent(meter(&world, &AudioBusId::SFX));

    world.get_mut::<AudioPlayback>(entity).unwrap().resume();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 20);
    assert_eq!(state(&world, entity), PlaybackState::Playing);
    assert_level(meter(&world, &AudioBusId::SFX).peak_left, 0.5);

    world.get_mut::<AudioPlayback>(entity).unwrap().pause();
    schedule.run(&mut world);
    world.get_mut::<AudioPlayback>(entity).unwrap().resume();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 20);
    assert_level(meter(&world, &AudioBusId::SFX).peak_left, 0.5);

    world.get_mut::<AudioPlayback>(entity).unwrap().stop();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 20);
    assert_eq!(state(&world, entity), PlaybackState::Stopped);
    assert_silent(meter(&world, &AudioBusId::SFX));
    assert!(world.resource::<Finished>().0.is_empty());

    world.get_mut::<AudioPlayback>(entity).unwrap().play();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 30);
    assert_level(meter(&world, &AudioBusId::SFX).peak_left, 0.5);
    world
        .entity_mut(entity)
        .remove::<AudioPlayer>()
        .insert(player);
    advance(&mut world, &mut schedule, 30);
    assert_eq!(state(&world, entity), PlaybackState::Idle);
    assert_silent(meter(&world, &AudioBusId::SFX));
    assert!(world.resource::<Finished>().0.is_empty());
}

#[test]
fn one_shots_measure_real_bus_output_through_mute_solo_volume_and_fade() {
    let mut mixer = AudioMixer::mock().unwrap();
    let music = AudioBusId::new(String::from("music"));
    mixer.add_bus(music.clone()).unwrap();
    let clip = tone(600);
    let music_playback = mixer.play_one_shot(&clip, &music).unwrap();
    drop(mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap());

    mixer.advance_mock(Duration::from_millis(20));
    assert_eq!(music_playback.state(), PlaybackState::Playing);
    assert_level(mixer.meter_snapshot()[&AudioBusId::MASTER].peak_left, 1.0);

    mixer.set_bus_volume(&music, 0.5).unwrap();
    mixer.set_bus_soloed(&music, true).unwrap();
    mixer.advance_mock(Duration::from_millis(20));
    let meters = mixer.meter_snapshot();
    assert_silent(meters[&AudioBusId::SFX]);
    assert_level(meters[&music].peak_left, 0.25);
    assert_level(meters[&AudioBusId::MASTER].peak_left, 0.25);

    mixer.set_bus_muted(&music, true).unwrap();
    mixer.advance_mock(Duration::from_millis(20));
    let meters = mixer.meter_snapshot();
    assert_silent(meters[&music]);
    assert_silent(meters[&AudioBusId::MASTER]);

    mixer.set_bus_muted(&music, false).unwrap();
    mixer.advance_mock(Duration::from_millis(20));
    mixer
        .fade_bus_volume(&music, 1.0, Duration::from_millis(100))
        .unwrap();
    mixer.advance_mock(Duration::from_millis(50));
    let halfway = mixer.meter_snapshot()[&music].peak_left;
    assert!(halfway > 0.25 && halfway < 0.5, "peak was {halfway}");

    mixer.set_bus_volume(&AudioBusId::MASTER, 0.5).unwrap();
    mixer.advance_mock(Duration::from_millis(70));
    let meters = mixer.meter_snapshot();
    assert_level(meters[&music].peak_left, 0.5);
    assert_level(meters[&AudioBusId::MASTER].peak_left, 0.25);
    assert_eq!(mixer.bus_settings(&music).unwrap().volume, 1.0);

    mixer.advance_mock(Duration::from_millis(600));
    assert_eq!(music_playback.state(), PlaybackState::Finished);
    assert_silent(mixer.meter_snapshot()[&AudioBusId::MASTER]);
}

#[test]
fn mute_interrupts_an_in_progress_fade_to_silence() {
    let mut mixer = AudioMixer::mock().unwrap();
    mixer.play_one_shot(&tone(500), &AudioBusId::SFX).unwrap();
    mixer.advance_mock(Duration::from_millis(20));
    mixer
        .fade_bus_volume(&AudioBusId::SFX, 0.0, Duration::from_secs(1))
        .unwrap();
    mixer.advance_mock(Duration::from_millis(20));
    assert!(mixer.meter_snapshot()[&AudioBusId::SFX].peak_left > 0.0);

    mixer.set_bus_muted(&AudioBusId::SFX, true).unwrap();
    mixer.advance_mock(Duration::from_millis(20));
    assert_silent(mixer.meter_snapshot()[&AudioBusId::SFX]);
}

#[test]
fn bus_and_mixer_pause_freeze_playback_positions_independently() {
    let mut mixer = AudioMixer::mock().unwrap();
    let clip = tone(200);
    let sfx = mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    let bgm = mixer.play_one_shot(&clip, &AudioBusId::BGM).unwrap();
    mixer.advance_mock(STEP);
    let start = sfx.position();
    assert!(start > Duration::ZERO);
    assert_eq!(bgm.position(), start);

    mixer.pause_bus(&AudioBusId::SFX).unwrap();
    mixer.set_bus_muted(&AudioBusId::BGM, true).unwrap();
    mixer.advance_mock(STEP);
    assert_eq!(sfx.state(), PlaybackState::Paused);
    assert_eq!(sfx.position(), start);
    assert!(bgm.position() > start);
    assert_silent(mixer.meter_snapshot()[&AudioBusId::MASTER]);
    let bgm_position = bgm.position();

    mixer.pause_all();
    let late_bus = AudioBusId::new("late");
    mixer.add_bus(late_bus.clone()).unwrap();
    let late = mixer.play_one_shot(&clip, &late_bus).unwrap();
    let late_start = late.position();
    mixer.advance_mock(Duration::from_millis(300));
    assert_eq!(sfx.position(), start);
    assert_eq!(bgm.position(), bgm_position);
    assert_eq!(late.position(), late_start);
    assert_eq!(mixer.bus_paused(&late_bus), Some(true));

    mixer.resume_bus(&AudioBusId::MASTER).unwrap();
    mixer.advance_mock(STEP);
    assert_eq!(sfx.position(), start);
    assert!(bgm.position() > bgm_position);
    assert!(late.position() > late_start);
    assert_eq!(mixer.bus_paused(&AudioBusId::SFX), Some(true));
    assert_eq!(mixer.bus_paused(&late_bus), Some(false));

    mixer.resume_bus(&AudioBusId::SFX).unwrap();
    mixer.advance_mock(STEP);
    assert_eq!(sfx.state(), PlaybackState::Playing);
    assert_eq!(sfx.position() - start, STEP);
    assert!(matches!(
        mixer.pause_bus(&AudioBusId::new("missing")),
        Err(AudioError::UnknownBus(_))
    ));
}

#[test]
fn ecs_pause_survives_bus_resume_and_stop_works_while_globally_paused() {
    let (mut world, mut schedule) = runtime();
    let clip = add_tone(&mut world, 200);
    let entity = world.spawn(AudioPlayer::new(clip)).id();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 20);
    let cursor = world.get::<AudioPlayback>(entity).unwrap().position();

    world.resource_mut::<AudioMixer>().pause_all();
    world.get_mut::<AudioPlayback>(entity).unwrap().pause();
    advance(&mut world, &mut schedule, 20);
    world.resource_mut::<AudioMixer>().resume_all();
    advance(&mut world, &mut schedule, 20);
    assert_eq!(state(&world, entity), PlaybackState::Paused);
    assert_eq!(
        world.get::<AudioPlayback>(entity).unwrap().position(),
        cursor
    );

    world.resource_mut::<AudioMixer>().pause_all();
    world.get_mut::<AudioPlayback>(entity).unwrap().stop();
    advance(&mut world, &mut schedule, 20);
    world.resource_mut::<AudioMixer>().resume_all();
    advance(&mut world, &mut schedule, 20);
    assert_eq!(state(&world, entity), PlaybackState::Stopped);
    assert_silent(meter(&world, &AudioBusId::SFX));
    assert!(world.resource::<Finished>().0.is_empty());
}

#[test]
fn moving_listener_and_emitter_change_stereo_levels() {
    let (mut world, mut schedule) = runtime();
    let clip = add_tone(&mut world, 200);
    let emitter = world
        .spawn((
            AudioPlayer::new(clip),
            SpatialAudio2d {
                min_distance: 2.0,
                max_distance: 10.0,
            },
        ))
        .id();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 20);
    assert_silent(meter(&world, &AudioBusId::SFX));

    let listener = world.spawn(AudioListener2d).id();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 20);
    let near = meter(&world, &AudioBusId::SFX);
    assert_level(near.peak_left, 0.5);
    assert_level(near.peak_right, 0.5);

    world
        .get_mut::<Transform>(listener)
        .unwrap()
        .set_xy(Vec2::new(-6.0, 0.0));
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 20);
    let farther = meter(&world, &AudioBusId::SFX);
    assert!(farther.peak_left > 0.0 && farther.peak_left < farther.peak_right);
    assert!(farther.peak_right < near.peak_right);

    world
        .get_mut::<Transform>(emitter)
        .unwrap()
        .set_xy(Vec2::new(12.0, 0.0));
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 20);
    assert_silent(meter(&world, &AudioBusId::SFX));
    assert_eq!(state(&world, emitter), PlaybackState::Playing);
}

#[test]
fn spatial_3d_uses_propagated_positions_and_listener_orientation() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 1_000);
    let rig = world
        .spawn(Transform::from_translation(Vec3::Z * 20.0))
        .id();
    let listener = world
        .spawn((AudioListener3d, Transform::default(), ChildOf(rig)))
        .id();
    let emitter = world
        .spawn((
            AudioPlayer::new(clip),
            SpatialAudio3d {
                min_distance: 1.0,
                max_distance: 10.0,
                ..SpatialAudio3d::default()
            },
            Transform::from_translation(Vec3::new(2.0, 0.0, 20.0)),
        ))
        .id();

    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    let right = meter(app.world(), &AudioBusId::SFX);
    assert!(right.peak_right > 0.5);
    assert_level(right.peak_left, 0.0);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(rig)
        .unwrap()
        .rotation = Quat::from_rotation_y(std::f32::consts::PI);
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    let left = meter(app.world(), &AudioBusId::SFX);
    assert_level(left.peak_left, right.peak_right);
    assert_level(left.peak_right, 0.0);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(emitter)
        .unwrap()
        .translation
        .z = 30.0;
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    assert_silent(meter(app.world(), &AudioBusId::SFX));

    let world = app.world_mut().unwrap();
    world.entity_mut(listener).remove::<AudioListener3d>();
    world.spawn(AudioListener2d);
    world.get_mut::<Transform>(emitter).unwrap().translation.z = 20.0;
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    assert_silent(meter(app.world(), &AudioBusId::SFX));
    assert_eq!(state(app.world(), emitter), PlaybackState::Playing);
}

#[test]
fn attenuation_curves_reach_the_same_endpoints_and_change_rendered_gain() {
    let (mut world, mut schedule) = runtime();
    let clip = add_tone(&mut world, 300);
    world.spawn(AudioListener2d);
    let emitter = world
        .spawn((
            AudioPlayer::new(clip),
            SpatialAudio2d {
                min_distance: 1.0,
                max_distance: 9.0,
            },
            Transform::from_xy(0.0, 5.0),
        ))
        .id();
    for (model, expected) in [
        (AttenuationModel::Linear, 0.25),
        (AttenuationModel::InverseDistance { rolloff: 1.0 }, 0.05),
        (
            AttenuationModel::Logarithmic { rolloff: 1.0 },
            0.5 * (1.0 - 5.0_f32.ln() / 9.0_f32.ln()),
        ),
        (AttenuationModel::Exponential { exponent: 2.0 }, 0.125),
    ] {
        assert_eq!(model.gain(0.0, 1.0, 9.0), 1.0);
        assert_eq!(model.gain(9.0, 1.0, 9.0), 0.0);
        world.entity_mut(emitter).insert(AudioAttenuation {
            model,
            pan_width: None,
        });
        schedule.run(&mut world);
        advance(&mut world, &mut schedule, 30);
        assert_level(meter(&world, &AudioBusId::SFX).peak_left, expected);
    }
}

#[test]
fn rotated_2d_listener_pans_nearby_sounds_using_the_configured_width() {
    use std::f32::consts::FRAC_PI_2;

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 500);
    let rig = world
        .spawn(Transform::IDENTITY.with_rotation_z(FRAC_PI_2))
        .id();
    world.spawn((AudioListener2d, ChildOf(rig)));
    world.spawn((
        AudioPlayer::new(clip),
        SpatialAudio2d {
            min_distance: 5.0,
            max_distance: 5_000.0,
        },
        Transform::from_xy(0.0, 2.0),
        AudioAttenuation {
            pan_width: Some(2.0),
            ..Default::default()
        },
    ));
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP * 2).unwrap();
    let right = meter(app.world(), &AudioBusId::SFX);
    assert_level(right.peak_left, 0.0);
    assert!(right.peak_right > 0.5);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(rig)
        .unwrap()
        .rotation = Quat::from_rotation_z(-FRAC_PI_2);
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP * 2).unwrap();
    let left = meter(app.world(), &AudioBusId::SFX);
    assert_level(left.peak_left, right.peak_right);
    assert_level(left.peak_right, 0.0);
}

#[test]
fn emitter_cone_uses_propagated_forward_and_smoothly_transitions_to_outer_gain() {
    use std::f32::consts::{FRAC_PI_3, FRAC_PI_4, PI};

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 500);
    let parent = world.spawn(Transform::default()).id();
    world.spawn((AudioListener3d, Transform::from_translation(-Vec3::Z)));
    world.spawn((
        AudioPlayer::new(clip),
        Transform::default(),
        ChildOf(parent),
        SpatialAudio3d {
            max_distance: 20.0,
            ..SpatialAudio3d::default()
        },
        AudioCone3d {
            inner_angle: FRAC_PI_3,
            outer_angle: 2.0 * FRAC_PI_3,
            outer_gain: 0.25,
        },
    ));
    for (rotation, expected) in [(0.0, 0.5), (FRAC_PI_4, 0.3125), (PI, 0.125)] {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(parent)
            .unwrap()
            .rotation = Quat::from_rotation_y(rotation);
        app.step_fixed(STEP).unwrap();
        app.step_fixed(STEP).unwrap();
        assert_level(meter(app.world(), &AudioBusId::SFX).peak_left, expected);
    }
}

#[test]
fn occlusion_attenuates_gain_and_filters_only_the_obstructed_voice() {
    let (mut world, mut schedule) = runtime();
    let dc = add_tone(&mut world, 1_000);
    let high_frequency = add_clip(&mut world, alternating_tone_wav(1_000));
    let blocked = world.spawn(AudioPlayer::new(dc)).id();
    let noisy = world
        .spawn(AudioPlayer {
            bus: AudioBusId::BGM,
            ..AudioPlayer::new(high_frequency)
        })
        .id();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 40);
    assert_level(meter(&world, &AudioBusId::BGM).peak_left, 0.5);

    world.entity_mut(blocked).insert(AudioOcclusion {
        factor: 0.5,
        min_gain: 0.2,
    });
    world.entity_mut(noisy).insert(AudioOcclusion {
        factor: 1.0,
        min_gain: 1.0,
    });
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 40);
    assert_level(meter(&world, &AudioBusId::SFX).peak_left, 0.3);
    assert!(meter(&world, &AudioBusId::BGM).peak_left < 0.01);

    world.entity_mut(noisy).remove::<AudioOcclusion>();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 40);
    assert_level(meter(&world, &AudioBusId::BGM).peak_left, 0.5);
}

#[test]
fn spatial_occlusion_filters_only_one_voice_on_a_shared_bus_and_recovers_clear_audio() {
    let (mut world, mut schedule) = runtime();
    // One period of a 6 kHz sine wave at the mock clock's 48 kHz sample rate.
    let period = [0, 11_585, 16_384, 11_585, 0, -11_585, -16_384, -11_585];
    let clip = add_clip(&mut world, periodic_tone_wav(1_000, &period));
    world.spawn((AudioListener3d, GlobalTransform::IDENTITY));
    let emitter = spawn_spatial_voice(&mut world, clip, -Vec3::X);
    spawn_spatial_voice(&mut world, clip, Vec3::X);
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 40);
    let clear = meter(&world, &AudioBusId::SFX);
    assert!(clear.peak_left > 0.25 && clear.peak_right > 0.25);
    assert_eq!(occlusion_targets(&world, emitter), (Some(1.0), None));

    let settings = AudioOcclusion3d {
        occluded_cutoff_hz: 1_000.0,
        max_gain_attenuation_db: 0.0,
        ..Default::default()
    };
    let quarter_cutoff = (20_000.0_f64 * (1_000.0_f64 / 20_000.0_f64).powf(0.25)) as f32;
    for (factor, cutoff, expected_ratio) in [
        (0.0, 20_000.0, 1.0..=1.0),
        (0.25, quarter_cutoff, 0.60..=0.85),
        (1.0, 1_000.0, 0.0..=0.04),
    ] {
        world.entity_mut(emitter).insert(AudioOcclusion3d {
            occlusion_factor: factor,
            ..settings
        });
        schedule.run(&mut world);
        advance(&mut world, &mut schedule, 40);
        assert_eq!(
            occlusion_targets(&world, emitter),
            (Some(1.0), Some(cutoff))
        );
        let output = meter(&world, &AudioBusId::SFX);
        assert_level(output.peak_right, clear.peak_right);
        let ratio = output.peak_left / clear.peak_left;
        assert!(
            expected_ratio.contains(&ratio),
            "filtered peak ratio {ratio}"
        );
    }

    world
        .get_mut::<AudioOcclusion3d>(emitter)
        .unwrap()
        .occlusion_factor = 0.0;
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 40);
    assert_eq!(meter(&world, &AudioBusId::SFX), clear);

    world
        .get_mut::<AudioOcclusion3d>(emitter)
        .unwrap()
        .clear_cutoff_hz = 8_000.0;
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 40);
    assert_eq!(
        occlusion_targets(&world, emitter),
        (Some(1.0), Some(8_000.0))
    );
    let ratio = meter(&world, &AudioBusId::SFX).peak_left / clear.peak_left;
    assert!(
        (0.55..0.75).contains(&ratio),
        "clear cutoff peak ratio {ratio}"
    );

    world.entity_mut(emitter).remove::<AudioOcclusion3d>();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 40);
    assert_eq!(occlusion_targets(&world, emitter), (Some(1.0), None));
    assert_eq!(meter(&world, &AudioBusId::SFX), clear);
}

#[test]
fn spatial_occlusion_crossfades_keep_a_correlated_signal_at_unity_gain() {
    let (mut world, mut schedule) = runtime();
    let clip = add_tone(&mut world, 1_000);
    world.spawn((AudioListener3d, GlobalTransform::IDENTITY));
    let emitter = spawn_spatial_voice(&mut world, clip, Vec3::ZERO);
    world.entity_mut(emitter).insert(AudioOcclusion3d {
        max_gain_attenuation_db: 0.0,
        ..Default::default()
    });
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 20);
    let clear = meter(&world, &AudioBusId::SFX).peak_left;
    assert!(clear > 0.1);

    for factor in [1.0, 0.0, 1.0] {
        world
            .get_mut::<AudioOcclusion3d>(emitter)
            .unwrap()
            .occlusion_factor = factor;
        schedule.run(&mut world);
        for _ in 0..20 {
            advance(&mut world, &mut schedule, 1);
            let ratio = meter(&world, &AudioBusId::SFX).peak_left / clear;
            assert!(ratio <= 1.01, "factor {factor}, peak ratio {ratio}");
        }
        assert_level(meter(&world, &AudioBusId::SFX).peak_left, clear);
    }
}

#[test]
fn spatial_occlusion_applies_decibels_independently_of_filtering() {
    let (mut world, mut schedule) = runtime();
    let clip = add_clip(&mut world, alternating_tone_wav(1_000));
    world.spawn((AudioListener3d, GlobalTransform::IDENTITY));
    let emitter = spawn_spatial_voice(&mut world, clip, Vec3::ZERO);
    let settings = AudioOcclusion3d {
        occluded_cutoff_hz: 20_000.0,
        clear_cutoff_hz: 20_000.0,
        max_gain_attenuation_db: 24.0,
        ..Default::default()
    };
    // Test positive gain loss in dB, clamping, and a non-finite runtime sample.
    for (factor, gain) in [(0.5, 0.251_188_64), (1.5, 0.063_095_73), (f32::NAN, 1.0)] {
        world.entity_mut(emitter).insert(AudioOcclusion3d {
            occlusion_factor: factor,
            ..settings
        });
        schedule.run(&mut world);
        advance(&mut world, &mut schedule, 40);
        let (effective_gain, cutoff) = occlusion_targets(&world, emitter);
        assert_level(effective_gain.unwrap(), gain);
        assert_eq!(cutoff, Some(20_000.0));
        assert_level(meter(&world, &AudioBusId::SFX).peak_left, 0.5 * gain);
    }
}

#[test]
fn spatial_occlusion_filters_and_attenuates_the_voice_reverb_send() {
    let tail_peak = |settings| {
        let (mut world, mut schedule) = runtime();
        world
            .resource_mut::<AudioMixer>()
            .add_reverb_send(
                AudioSendId::new("room"),
                ReverbSendConfig {
                    feedback: 0.0,
                    ..Default::default()
                },
            )
            .unwrap();
        world.spawn((AudioListener3d, GlobalTransform::IDENTITY));
        world.spawn((
            AudioReverbZone3d {
                send_track: "room".into(),
                wet_level: 1.0,
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let mut wav = alternating_tone_wav(15);
        wav[48..].fill(0);
        let clip = add_clip(&mut world, wav);
        let emitter = spawn_spatial_voice(&mut world, clip, Vec3::ZERO);
        world.entity_mut(emitter).insert(settings);
        schedule.run(&mut world);
        advance(&mut world, &mut schedule, 16);
        (0..80)
            .map(|_| {
                advance(&mut world, &mut schedule, 1);
                assert_silent(meter(&world, &AudioBusId::SFX));
                meter(&world, &AudioBusId::MASTER).peak_left
            })
            .fold(0.0_f32, f32::max)
    };
    let settings = AudioOcclusion3d {
        occluded_cutoff_hz: 120.0,
        max_gain_attenuation_db: 0.0,
        ..Default::default()
    };
    let clear = tail_peak(settings);
    let filtered = tail_peak(AudioOcclusion3d {
        occlusion_factor: 1.0,
        ..settings
    });
    let attenuated = tail_peak(AudioOcclusion3d {
        occlusion_factor: 1.0,
        occluded_cutoff_hz: settings.clear_cutoff_hz,
        max_gain_attenuation_db: 12.0,
        ..settings
    });
    assert!(clear > 0.001, "clear reverb peak {clear}");
    assert!(filtered < clear * 0.1, "filtered reverb peak {filtered}");
    assert_level(attenuated / clear, 0.251_188_64);
}

#[test]
fn spatial_occlusion_schema_registers_and_persists_only_authored_controls() {
    let mut app = App::new();
    app.add_plugins((nara_reflect::ComponentRegistryPlugin, AudioPlugin::mock()))
        .unwrap();
    let registry = nara_reflect::component_registry(app.world()).unwrap();
    let schema = AudioOcclusion3d::type_schema().unwrap();
    assert!(registry.components().contains(&schema));
    assert!(builtin_audio_schemas().unwrap().contains(&schema));
    assert_eq!(schema.id().as_str(), "nara.AudioOcclusion3d");

    let authored = AudioOcclusion3d {
        occluded_cutoff_hz: 900.0,
        clear_cutoff_hz: 16_000.0,
        max_gain_attenuation_db: 9.0,
        smoothing_speed: 8.0,
        ..Default::default()
    };
    let sample = AudioOcclusion3d {
        occlusion_factor: 0.5,
        ..authored
    };
    let encoded = sample.encode_component().unwrap();
    assert_eq!(encoded, authored.encode_component().unwrap());
    assert_eq!(
        AudioOcclusion3d::decode_component((&encoded).into()).unwrap(),
        authored
    );
    let cooked = sample.encode_postcard().unwrap();
    assert_eq!(
        AudioOcclusion3d::decode_postcard(&cooked).unwrap(),
        authored
    );
    assert!(
        AudioOcclusion3d {
            occluded_cutoff_hz: 17_000.0,
            ..authored
        }
        .encode_component()
        .is_err()
    );
}

#[cfg(feature = "scene-runtime")]
#[test]
fn spatial_occlusion_spawns_from_a_cooked_scene_with_the_audio_plugin() {
    use nara_scene::{
        SceneAsset, SceneManager, ScenePlugin, authoring::SceneDocument,
        cook::cook_flattened_scene, instantiate_scene_asset_sync,
    };

    let mut app = App::new();
    app.add_plugins((
        nara_reflect::ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        AudioPlugin::mock(),
    ))
    .unwrap();
    let registry = nara_reflect::component_registry(app.world()).unwrap();
    let scene_id = "0193a100-1111-7000-8000-000000000010";
    let document = SceneDocument::parse_with(
        r#"Scene(
            version: 1,
            id: "0193a100-1111-7000-8000-000000000010",
            entities: [(
                id: "0193a100-1111-7000-8000-000000000011",
                name: "Emitter",
                components: { "nara.AudioOcclusion3d": (occluded_cutoff_hz: 800.0) },
            )],
        )"#,
        registry.components(),
    )
    .unwrap();
    let cooked = cook_flattened_scene(&document, registry).unwrap();
    let asset = SceneAsset::from_cooked(cooked.bytes).unwrap();
    let world = app.world_mut().unwrap();
    let outcome =
        instantiate_scene_asset_sync(world, scene_id.parse().unwrap(), &asset, Default::default())
            .unwrap();
    let entities = world
        .resource::<SceneManager>()
        .entities(outcome.instance)
        .unwrap();
    assert_eq!(
        world.get::<AudioOcclusion3d>(entities[&document.entities[0].id]),
        Some(&AudioOcclusion3d {
            occluded_cutoff_hz: 800.0,
            ..Default::default()
        })
    );
}

#[test]
fn spatial_occlusion_producers_see_propagated_poses_before_fixed_player_updates() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, AudioPlugin::mock()))
        .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|mut emitters: Query<(&GlobalTransform, &mut AudioOcclusion3d)>| {
            for (pose, mut occlusion) in &mut emitters {
                occlusion.occlusion_factor = pose.translation().z;
            }
        })
        .after(SpatialSet::PostRebaseRefresh)
        .before(AudioSpatialSet)
        .in_set(FixedUpdateSet::Finalize),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 1_000);
    let parent = world.spawn(Transform::default()).id();
    world.spawn((AudioListener3d, Transform::default()));
    let emitter = world
        .spawn((
            AudioPlayer::new(clip),
            SpatialAudio3d::default(),
            AudioOcclusion3d::default(),
            Transform::default(),
            ChildOf(parent),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        occlusion_targets(app.world(), emitter),
        (Some(1.0), Some(20_000.0))
    );

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(parent)
        .unwrap()
        .translation
        .z = 1.0;
    app.step_fixed(STEP).unwrap();
    let (gain, cutoff) = occlusion_targets(app.world(), emitter);
    assert_level(gain.unwrap(), 10.0_f32.powf(-18.0 / 20.0));
    assert_eq!(cutoff, Some(1_000.0));
}

#[test]
fn active_listener_selection_skips_invalid_poses_and_orders_by_entity_bits() {
    let (mut world, mut schedule) = runtime();
    let mut entities: [_; 4] = std::array::from_fn(|_| world.spawn_empty().id());
    entities.sort_unstable_by_key(|entity| entity.to_bits());
    let poses = [
        GlobalTransform::from_transform(Transform::from_translation(Vec3::splat(f32::NAN))),
        GlobalTransform::from_transform(Transform {
            scale: Vec3::ZERO,
            ..Default::default()
        }),
        GlobalTransform::IDENTITY,
        GlobalTransform::from_transform(Transform::from_translation(Vec3::Z * 20.0)),
    ];
    let listeners = entities.into_iter().zip(&poses).rev();
    assert_eq!(select_audio_listener_3d(listeners).unwrap().0, entities[2]);
    for (entity, pose) in entities.into_iter().zip(poses) {
        world.entity_mut(entity).insert((AudioListener3d, pose));
    }
    let clip = add_tone(&mut world, 1_000);
    let emitter = spawn_spatial_voice(&mut world, clip, Vec3::ZERO);
    schedule.run(&mut world);
    assert_eq!(occlusion_targets(&world, emitter), (Some(1.0), None));
}

#[test]
fn realtime_players_start_and_advance_in_update_while_virtual_time_is_paused() {
    let mut app = App::new();
    app.add_plugins(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 1_000);
    let gameplay = world.spawn(AudioPlayer::new(clip)).id();
    app.step_fixed(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    let gameplay_start = world.get::<AudioPlayback>(gameplay).unwrap().position();
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
    let ui = world
        .spawn(AudioPlayer {
            bus: AudioBusId::VOICE,
            ..AudioPlayer::new(clip).with_clock_mode(AudioClockMode::Realtime)
        })
        .id();
    app.update_with_delta(STEP).unwrap();
    assert_eq!(state(app.world(), ui), PlaybackState::Playing);
    app.update_with_delta(STEP * 3).unwrap();
    let world = app.world();
    assert_eq!(world.resource::<VirtualTime>().delta, Duration::ZERO);
    assert_eq!(state(world, gameplay), PlaybackState::Paused);
    assert_eq!(
        world.get::<AudioPlayback>(gameplay).unwrap().position(),
        gameplay_start
    );
    assert!(
        world
            .get::<AudioPlayback>(ui)
            .unwrap()
            .position()
            .unwrap()
            .abs_diff(STEP * 3)
            < Duration::from_millis(1)
    );
    assert!(meter(world, &AudioBusId::VOICE).peak_left > 0.0);

    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(false);
    app.update_with_delta(STEP * 2).unwrap();
    let world = app.world();
    assert!(world.get::<AudioPlayback>(gameplay).unwrap().position() > gameplay_start);
    assert!(
        world
            .get::<AudioPlayback>(ui)
            .unwrap()
            .position()
            .unwrap()
            .abs_diff(STEP * 5)
            < Duration::from_millis(1)
    );
}

#[test]
fn moving_a_live_realtime_voice_to_gameplay_holds_while_virtual_time_is_paused() {
    let mut app = App::new();
    app.add_plugins(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
    let clip = add_tone(world, 1_000);
    let entity = world
        .spawn(AudioPlayer::new(clip).with_clock_mode(AudioClockMode::Realtime))
        .id();
    app.update_with_delta(STEP).unwrap();
    app.update_with_delta(STEP).unwrap();
    let position = |app: &App| {
        app.world()
            .get::<AudioPlayback>(entity)
            .unwrap()
            .position()
            .unwrap()
    };
    let before = position(&app);
    assert!(before > Duration::ZERO);

    let world = app.world_mut().unwrap();
    world.get_mut::<AudioPlayer>(entity).unwrap().clock_mode = AudioClockMode::Gameplay;
    app.update_with_delta(STEP * 2).unwrap();
    assert_eq!(position(&app), before);
    assert_eq!(state(app.world(), entity), PlaybackState::Paused);

    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(false);
    app.update_with_delta(STEP * 2).unwrap();
    assert!(position(&app) > before);
    assert_eq!(state(app.world(), entity), PlaybackState::Playing);
}

#[test]
fn realtime_players_continue_under_managed_host_pause() {
    let mut app = App::new();
    app.add_plugins(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 1_000);
    let gameplay = world.spawn(AudioPlayer::new(clip)).id();
    let ui = world
        .spawn(AudioPlayer {
            bus: AudioBusId::VOICE,
            ..AudioPlayer::new(clip).with_clock_mode(AudioClockMode::Realtime)
        })
        .id();

    let mut runtime = RuntimeInstance::start(app).unwrap();
    assert_eq!(runtime.drive(STEP).unwrap().state(), RuntimeState::Running);
    assert_eq!(runtime.drive(STEP).unwrap().state(), RuntimeState::Running);
    let gameplay_before = runtime
        .world()
        .get::<AudioPlayback>(gameplay)
        .unwrap()
        .position();
    let ui_before = runtime
        .world()
        .get::<AudioPlayback>(ui)
        .unwrap()
        .position()
        .unwrap();

    assert!(matches!(
        runtime.request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Accepted(_)
    ));
    assert_eq!(
        runtime.drive_elapsed(STEP * 2).unwrap().state(),
        RuntimeState::Paused
    );
    assert_eq!(
        runtime.drive_elapsed(STEP * 2).unwrap().state(),
        RuntimeState::Paused
    );
    let world = runtime.world();
    assert_eq!(state(world, gameplay), PlaybackState::Paused);
    assert_eq!(
        world.get::<AudioPlayback>(gameplay).unwrap().position(),
        gameplay_before
    );
    assert_eq!(state(world, ui), PlaybackState::Playing);
    assert!(
        world
            .get::<AudioPlayback>(ui)
            .unwrap()
            .position()
            .unwrap()
            .saturating_sub(ui_before)
            .abs_diff(STEP * 4)
            < Duration::from_millis(1)
    );
    runtime.finish().unwrap();
}

#[test]
fn clip_transport_seeks_when_paused_and_applies_play_and_stop_fades() {
    let (mut world, mut schedule) = runtime();
    let clip = add_tone(&mut world, 1_000);
    let player = world
        .spawn(AudioPlayer {
            autoplay: false,
            ..AudioPlayer::new(clip)
        })
        .id();
    let millis = Duration::from_millis;
    let mut playback = world.get_mut::<AudioPlayback>(player).unwrap();
    playback.play_with_fade(millis(100));
    playback.seek(millis(100));
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 50);
    let fade_in = meter(&world, &AudioBusId::SFX).peak_left;
    assert!(fade_in > 0.0 && fade_in < 0.1);
    advance(&mut world, &mut schedule, 70);
    assert_level(meter(&world, &AudioBusId::SFX).peak_left, 0.5);

    let mut playback = world.get_mut::<AudioPlayback>(player).unwrap();
    playback.pause();
    playback.seek(millis(500));
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 50);
    assert_eq!(
        world.get::<AudioPlayback>(player).unwrap().position(),
        Some(millis(500))
    );
    assert_silent(meter(&world, &AudioBusId::SFX));
    world.get_mut::<AudioPlayback>(player).unwrap().resume();
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 50);
    assert!(
        world
            .get::<AudioPlayback>(player)
            .unwrap()
            .position()
            .unwrap()
            .abs_diff(millis(550))
            < millis(1)
    );

    world
        .get_mut::<AudioPlayback>(player)
        .unwrap()
        .stop_with_fade(millis(100));
    schedule.run(&mut world);
    advance(&mut world, &mut schedule, 50);
    let fade_out = meter(&world, &AudioBusId::SFX).peak_left;
    assert!(fade_out > 0.0 && fade_out < 0.1);
    advance(&mut world, &mut schedule, 70);
    assert_eq!(state(&world, player), PlaybackState::Stopped);
    assert_silent(meter(&world, &AudioBusId::SFX));
    assert!(world.resource::<Finished>().0.is_empty());
}

#[test]
fn one_shot_controls_and_jitter_affect_rendered_position_and_levels() {
    let mut mixer = AudioMixer::mock().unwrap();
    let clip = tone(1000);
    let options = OneShotOptions {
        volume: 0.5,
        pitch: 2.0,
        pan: -1.0,
        bus: AudioBusId::VOICE,
        ..Default::default()
    };
    let voice = mixer.play_one_shot_with(&clip, options).unwrap();
    mixer.advance_mock(STEP);
    assert!(voice.position().abs_diff(STEP * 2) < Duration::from_millis(1));
    let meters = mixer.meter_snapshot();
    assert_level(meters[&AudioBusId::VOICE].peak_left, 0.25 * 2.0_f32.sqrt());
    assert_level(meters[&AudioBusId::VOICE].peak_right, 0.0);
    assert_silent(meters[&AudioBusId::SFX]);

    let measure = |mixer: &mut AudioMixer, clip: &AudioClip| {
        let voice = mixer
            .play_one_shot_with(
                clip,
                OneShotOptions {
                    pitch_jitter: 0.25,
                    volume_jitter: 0.2,
                    ..Default::default()
                },
            )
            .unwrap();
        mixer.advance_mock(STEP);
        let peak = mixer.meter_snapshot()[&AudioBusId::SFX].peak_left;
        assert!((0.4..=0.6).contains(&peak));
        assert!(
            (Duration::from_millis(14)..=Duration::from_millis(26)).contains(&voice.position())
        );
        (voice.position(), peak)
    };
    let short_clip = tone(30);
    let first = measure(&mut mixer, &short_clip);
    mixer.advance_mock(STEP * 3);
    let second = measure(&mut mixer, &short_clip);
    assert_ne!(first.0, second.0);
    assert_ne!(first.1, second.1);
    assert!(matches!(
        mixer.play_one_shot_with(
            &clip,
            OneShotOptions {
                pan: f32::NAN,
                ..Default::default()
            }
        ),
        Err(AudioError::InvalidPan)
    ));
}

#[test]
fn clip_bank_round_robins_distinct_handles_and_samples_repeatable_ranges() {
    let handles = [
        allocate_anonymous_handle().unwrap(),
        allocate_anonymous_handle().unwrap(),
    ];
    let mut bank = AudioClipBank::new(vec![handles[0], handles[0], handles[1]]);
    bank.pitch_range = (0.8, 1.2);
    bank.volume_range = (0.4, 0.8);
    let mut duplicate = bank.clone();
    let mut previous_pitch = 0.0;
    for expected in handles.into_iter().cycle().take(6) {
        let (clip, options) = bank.select().unwrap().unwrap();
        assert_eq!(
            (clip, options.clone()),
            duplicate.select().unwrap().unwrap()
        );
        assert_eq!(clip, expected);
        assert!((0.8..=1.2).contains(&options.pitch));
        assert!((0.4..=0.8).contains(&options.volume));
        assert_ne!(previous_pitch, options.pitch);
        previous_pitch = options.pitch;
    }
    bank.clips.clear();
    assert!(bank.select().unwrap().is_none());
}

#[test]
fn bank_cooldown_uses_successful_starts_and_preserves_selection() {
    let first = allocate_anonymous_handle().unwrap();
    let second = allocate_anonymous_handle().unwrap();
    let mut clips = Assets::default();
    clips.insert(first, tone(500));
    clips.insert(second, tone(10));
    let mut mixer = AudioMixer::mock().unwrap();
    let mut bank = AudioClipBank::new([first, second]).with_cooldown_secs(0.1);
    let long = bank.play_one_shot(&mut mixer, &clips).unwrap().unwrap();
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_none());
    mixer.advance_mock(Duration::from_millis(99));
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_none());
    mixer.advance_mock(Duration::from_millis(1));
    let short = bank.play_one_shot(&mut mixer, &clips).unwrap().unwrap();
    mixer.advance_mock(Duration::from_millis(30));
    assert!(long.is_playing());
    assert!(short.is_finished());
    for invalid in [-1.0, f32::NAN, f32::INFINITY] {
        bank.cooldown_secs = invalid;
        assert!(matches!(
            bank.play_one_shot(&mut mixer, &clips),
            Err(AudioError::InvalidVariation)
        ));
    }
}

#[test]
fn missing_clips_and_failed_routes_do_not_consume_bank_limits() {
    let missing = allocate_anonymous_handle().unwrap();
    let ready = allocate_anonymous_handle().unwrap();
    let mut clips = Assets::default();
    clips.insert(ready, tone(100));
    let mut mixer = AudioMixer::mock().unwrap();
    let mut bank = AudioClipBank::new([missing, ready])
        .with_cooldown_secs(1.0)
        .with_max_polyphony(1)
        .with_bus("missing");
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_none());
    assert!(matches!(
        bank.play_one_shot(&mut mixer, &clips),
        Err(AudioError::UnknownBus(_))
    ));
    bank.bus = AudioBusId::SFX;
    clips.insert(missing, tone(100));
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_some());
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_none());
}

#[test]
fn bank_slots_follow_voices_through_handle_drop_stop_and_completion() {
    let clip = allocate_anonymous_handle().unwrap();
    let mut clips = Assets::default();
    clips.insert(clip, tone(100));
    let mut mixer = AudioMixer::mock().unwrap();
    let mut bank = AudioClipBank::new([clip]).with_max_polyphony(2);
    let first = bank.play_one_shot(&mut mixer, &clips).unwrap().unwrap();
    drop(bank.play_one_shot(&mut mixer, &clips).unwrap().unwrap());
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_none());
    first.stop();
    assert_eq!(first.state(), PlaybackState::Stopped);
    let next = bank.play_one_shot(&mut mixer, &clips).unwrap().unwrap();
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_none());
    mixer.advance_mock(Duration::from_millis(150));
    assert!(next.is_finished());
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_some());
    let mut muted = AudioClipBank::new([clip]).with_max_polyphony(0);
    assert!(muted.play_one_shot(&mut mixer, &clips).unwrap().is_none());
    let mut unlimited = AudioClipBank::new([clip]);
    for _ in 0..4 {
        assert!(
            unlimited
                .play_one_shot(&mut mixer, &clips)
                .unwrap()
                .is_some()
        );
    }
}

#[test]
fn clip_bank_plays_resident_clips_without_stalling_on_a_missing_handle() {
    let missing = allocate_anonymous_handle().unwrap();
    let ready = allocate_anonymous_handle().unwrap();
    let mut clips = nara_asset::Assets::default();
    clips.insert(ready, tone(1_000));
    let mut mixer = AudioMixer::mock().unwrap();
    let mut bank = AudioClipBank::new(vec![missing, ready]);
    assert!(bank.play_one_shot(&mut mixer, &clips).unwrap().is_none());
    let voice = bank.play_one_shot(&mut mixer, &clips).unwrap().unwrap();
    assert_eq!(voice.state(), PlaybackState::Playing);
    assert!(
        AudioClipBank::default()
            .play_one_shot(&mut mixer, &clips)
            .unwrap()
            .is_none()
    );
}

#[test]
fn bus_hierarchy_preserves_child_routes_through_volume_mute_solo_and_pause() {
    let mut mixer = AudioMixer::mock().unwrap();
    let effects = AudioBusId::new("effects");
    let footsteps = AudioBusId::new("footsteps");
    mixer.add_bus(effects.clone()).unwrap();
    mixer.create_sub_bus(footsteps.clone(), &effects).unwrap();
    assert_eq!(mixer.bus_parent(&footsteps), Some(&effects));
    let clip = tone(1_000);
    let voice = mixer.play_one_shot(&clip, &footsteps).unwrap();
    mixer.play_one_shot(&clip, &effects).unwrap();
    mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    mixer.set_bus_volume(&effects, 0.5).unwrap();
    mixer.set_bus_volume(&footsteps, 0.5).unwrap();
    mixer.set_bus_soloed(&footsteps, true).unwrap();
    mixer.advance_mock(STEP);
    let meters = mixer.meter_snapshot();
    assert_level(meters[&footsteps].peak_left, 0.25);
    assert_level(meters[&effects].peak_left, 0.125);
    assert_level(meters[&AudioBusId::MASTER].peak_left, 0.125);
    assert_silent(meters[&AudioBusId::SFX]);

    mixer.set_bus_soloed(&effects, true).unwrap();
    mixer.set_bus_soloed(&footsteps, false).unwrap();
    mixer.advance_mock(STEP);
    assert_level(mixer.meter_snapshot()[&AudioBusId::MASTER].peak_left, 0.375);
    mixer.set_bus_muted(&effects, true).unwrap();
    mixer.advance_mock(STEP);
    assert_silent(mixer.meter_snapshot()[&AudioBusId::MASTER]);
    assert_level(mixer.meter_snapshot()[&footsteps].peak_left, 0.25);

    mixer.pause_bus(&effects).unwrap();
    let position = voice.position();
    mixer.advance_mock(STEP);
    assert_eq!(voice.state(), PlaybackState::Paused);
    assert_eq!(voice.position(), position);
    mixer.resume_bus(&effects).unwrap();
    mixer.advance_mock(STEP);
    assert!(voice.position() > position);
}

#[test]
fn ducking_attacks_and_releases_on_the_render_clock() {
    let mut mixer = AudioMixer::mock().unwrap();
    let peak = |mixer: &AudioMixer| mixer.meter_snapshot()[&AudioBusId::BGM].peak_left;
    mixer.set_bus_volume(&AudioBusId::BGM, 0.8).unwrap();
    mixer
        .set_bus_ducking(
            &AudioBusId::BGM,
            BusDucking {
                trigger: AudioBusId::VOICE,
                threshold: 0.2,
                duck_gain: 0.25,
                attack: STEP * 4,
                release: STEP * 5,
            },
        )
        .unwrap();
    mixer.play_one_shot(&tone(1_000), &AudioBusId::BGM).unwrap();
    mixer.set_bus_volume(&AudioBusId::VOICE, 0.2).unwrap();
    mixer
        .play_one_shot(&tone(1_000), &AudioBusId::VOICE)
        .unwrap();
    mixer.advance_mock(STEP * 6);
    assert_level(peak(&mixer), 0.4);

    mixer.set_bus_volume(&AudioBusId::VOICE, 1.0).unwrap();
    mixer.advance_mock(STEP * 2);
    assert!((0.1..0.4).contains(&peak(&mixer)));
    mixer.advance_mock(STEP * 4);
    assert_level(peak(&mixer), 0.1);
    mixer.set_bus_muted(&AudioBusId::VOICE, true).unwrap();
    mixer.advance_mock(STEP * 2);
    assert!((0.1..0.4).contains(&peak(&mixer)));
    mixer.advance_mock(STEP * 5);
    assert_level(peak(&mixer), 0.4);
}

#[test]
fn full_bus_replaces_the_oldest_lowest_priority_voice_and_rejects_equal_priority() {
    let mut mixer = AudioMixer::mock().unwrap();
    let clip = tone(150);
    let options = |priority| OneShotOptions {
        priority,
        ..Default::default()
    };
    let protected = mixer.play_one_shot_with(&clip, options(2)).unwrap();
    let oldest = mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    let second = mixer.play_one_shot(&clip, &AudioBusId::SFX).unwrap();
    for _ in 3..128 {
        mixer.play_one_shot_with(&clip, options(2)).unwrap();
    }
    assert!(matches!(
        mixer.play_one_shot(&clip, &AudioBusId::SFX),
        Err(AudioError::SoundCapacity(_))
    ));

    let replacement = mixer.play_one_shot_with(&clip, options(1)).unwrap();
    assert_eq!(oldest.state(), PlaybackState::Stopped);
    assert_eq!(second.state(), PlaybackState::Playing);
    mixer.play_one_shot_with(&clip, options(1)).unwrap();
    assert_eq!(second.state(), PlaybackState::Stopped);
    assert!(matches!(
        mixer.play_one_shot_with(&clip, options(1)),
        Err(AudioError::SoundCapacity(_))
    ));

    mixer.advance_mock(STEP);
    assert!(replacement.position() > Duration::ZERO);
    assert!(protected.position() > Duration::ZERO);
    assert_eq!(oldest.position(), Duration::ZERO);
    mixer.advance_mock(STEP * 10);
    assert_eq!(protected.state(), PlaybackState::Finished);
    assert!(mixer.play_one_shot(&clip, &AudioBusId::SFX).is_ok());
}

#[test]
fn mock_accumulates_fractional_samples() {
    let mut mixer = AudioMixer::mock().unwrap();
    assert_eq!(mixer.output(), AudioOutput::Mock);
    let sound = mixer.play_one_shot(&tone(20), &AudioBusId::SFX).unwrap();
    for _ in 0..2 {
        mixer.advance_mock(Duration::from_micros(10));
    }
    assert_silent(mixer.meter_snapshot()[&AudioBusId::SFX]);
    mixer.advance_mock(Duration::from_micros(10));
    assert_level(mixer.meter_snapshot()[&AudioBusId::SFX].peak_left, 0.5);
    assert_eq!(sound.state(), PlaybackState::Playing);
}

#[test]
fn rejects_invalid_clip_and_playback_settings() {
    assert!(matches!(
        AudioClip::from_bytes(b"not an audio file"),
        Err(AudioClipError::Decode(_))
    ));
    let (mut world, mut schedule) = runtime();
    let clip = add_tone(&mut world, 20);
    let entity = world
        .spawn(AudioPlayer {
            pitch: f32::NAN,
            ..AudioPlayer::new(clip)
        })
        .id();
    schedule.run(&mut world);
    let playback = world.get::<AudioPlayback>(entity).unwrap();
    assert_eq!(playback.state(), PlaybackState::Failed);
    assert!(matches!(playback.error(), Some(AudioError::InvalidPitch)));
}

#[cfg(not(feature = "device"))]
#[test]
fn default_output_is_mock_when_device_support_is_disabled() {
    let mixer = AudioMixer::new().unwrap();
    assert_eq!(mixer.output(), AudioOutput::Mock);
    assert!(mixer.device_error().is_none());
}

#[derive(Default, Resource)]
struct Finished(Vec<(Entity, Handle<AudioClip>, PlaybackState)>);

fn runtime() -> (World, Schedule) {
    let mut world = World::new();
    setup_audio(&mut world, AudioMixer::mock().unwrap());
    world.init_resource::<Finished>();
    world.add_observer(
        |event: On<AudioFinished>,
         players: Query<&AudioPlayback>,
         mut finished: ResMut<Finished>| {
            finished.0.push((
                event.entity,
                event.clip,
                players.get(event.entity).unwrap().state(),
            ));
        },
    );
    let mut schedule = Schedule::default();
    schedule.add_systems(update_audio_players);
    (world, schedule)
}

fn advance(world: &mut World, schedule: &mut Schedule, millis: u64) {
    world
        .resource_mut::<AudioMixer>()
        .advance_mock(Duration::from_millis(millis));
    schedule.run(world);
}

fn state(world: &World, entity: Entity) -> PlaybackState {
    world.get::<AudioPlayback>(entity).unwrap().state()
}

fn meter(world: &World, bus: &AudioBusId) -> AudioBusMeter {
    world.resource::<AudioMixer>().meter_snapshot()[bus]
}

fn assert_level(actual: f32, expected: f32) {
    assert!((actual - expected).abs() < 0.001, "{actual} != {expected}");
}

fn assert_silent(meter: AudioBusMeter) {
    assert_eq!(meter, AudioBusMeter::default());
}

pub(super) fn add_tone(world: &mut World, millis: u32) -> Handle<AudioClip> {
    let handle = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(handle, tone(millis));
    handle
}

fn add_clip(world: &mut World, wav: Vec<u8>) -> Handle<AudioClip> {
    let handle = allocate_anonymous_handle().unwrap();
    world
        .resource_mut::<Assets<AudioClip>>()
        .insert(handle, AudioClip::from_bytes(wav).unwrap());
    handle
}

fn alternating_tone_wav(millis: u32) -> Vec<u8> {
    periodic_tone_wav(millis, &[16_384, -16_384])
}

fn periodic_tone_wav(millis: u32, period: &[i16]) -> Vec<u8> {
    let mut wav = tone_wav(millis);
    for (sample, value) in wav[44..]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(period.iter().cycle())
    {
        sample.copy_from_slice(&value.to_le_bytes());
    }
    wav
}

fn spawn_spatial_voice(world: &mut World, clip: Handle<AudioClip>, position: Vec3) -> Entity {
    world
        .spawn((
            AudioPlayer::new(clip),
            SpatialAudio3d::default(),
            GlobalTransform::from_transform(Transform::from_translation(position)),
        ))
        .id()
}

fn occlusion_targets(world: &World, emitter: Entity) -> (Option<f32>, Option<f32>) {
    let playback = world.get::<AudioPlayback>(emitter).unwrap();
    (playback.effective_gain(), playback.occlusion_cutoff_hz())
}

fn tone(millis: u32) -> AudioClip {
    let clip = AudioClip::from_bytes(tone_wav(millis)).unwrap();
    assert_eq!(clip.duration(), Duration::from_millis(u64::from(millis)));
    clip
}

pub(super) fn tone_wav(millis: u32) -> Vec<u8> {
    let frames = millis * 48;
    let data_bytes = frames * 2;
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend_from_slice(&48_000_u32.to_le_bytes());
    wav.extend_from_slice(&96_000_u32.to_le_bytes());
    wav.extend_from_slice(b"\x02\0\x10\0data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for _ in 0..frames {
        wav.extend_from_slice(&16_384_i16.to_le_bytes());
    }
    wav
}

#[cfg(feature = "cooked")]
#[test]
fn authored_clip_waiters_resume_when_the_same_mount_becomes_resident() {
    use nara_asset::{
        AssetLoadError, AssetProductRef, AssetServer, LoadState, RuntimeAssetBackend,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct ColdClip {
        ready: Arc<AtomicBool>,
        bytes: Vec<u8>,
    }

    impl RuntimeAssetBackend for ColdClip {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            id: AssetId,
            _: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            self.probe_resident(AssetProductRef::primary(id), None)?;
            Ok(self.bytes.clone())
        }

        fn probe_resident(
            &self,
            reference: AssetProductRef,
            _: Option<NpakEntryKind>,
        ) -> Result<(), AssetLoadError> {
            assert_eq!(
                reference,
                AssetProductRef::primary(CLIP_ID.parse().unwrap())
            );
            if self.ready.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(AssetLoadError::NotResident { reference })
            }
        }
    }

    let ready = Arc::new(AtomicBool::new(false));
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AudioPlugin::mock()))
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(ColdClip {
            ready: ready.clone(),
            bytes: cook_audio(&tone_wav(200)).unwrap(),
        }))
        .unwrap();
    let generation = |world: &World| world.resource::<AssetServer>().runtime_source_generation();
    let mount = generation(app.world());
    let world = app.world_mut().unwrap();
    let [autoplay, manual, idle] = [true, false, false].map(|autoplay| {
        world
            .spawn(AudioClipSource {
                clip: CLIP_ID.parse().unwrap(),
                bus: "sfx".to_owned(),
                volume: 1.0,
                looping: true,
                autoplay,
                spatial: false,
            })
            .id()
    });
    world.get_mut::<AudioPlayback>(manual).unwrap().play();
    app.step_fixed(STEP).unwrap();
    let clip = app.world().get::<AudioPlayer>(autoplay).unwrap().clip;
    let mut can_poll = poll_budget();
    loop {
        let load = app.world().resource::<AssetStates>().state(clip.id());
        if load.is_some_and(|state| matches!(state.load_state(), LoadState::NotResident { .. })) {
            break;
        }
        assert!(can_poll(), "clip load never deferred: {load:?}");
        app.step_fixed(STEP).unwrap();
        std::thread::yield_now();
    }
    for entity in [autoplay, manual] {
        assert_eq!(state(app.world(), entity), PlaybackState::WaitingForClip);
    }
    assert_eq!(state(app.world(), idle), PlaybackState::Idle);

    ready.store(true, Ordering::Release);
    let mut can_poll = poll_budget();
    while [autoplay, manual]
        .into_iter()
        .any(|entity| state(app.world(), entity) != PlaybackState::Playing)
    {
        assert!(can_poll(), "resident clip did not resume both waiters");
        app.step_fixed(STEP).unwrap();
        std::thread::yield_now();
    }
    assert_eq!(generation(app.world()), mount);
    for entity in [autoplay, manual, idle] {
        assert_eq!(app.world().get::<AudioPlayer>(entity).unwrap().clip, clip);
    }
    assert_eq!(state(app.world(), idle), PlaybackState::Idle);
}

#[test]
fn simulation_ticks_cannot_start_advance_or_despawn_live_audio() {
    let mut app = App::new();
    app.add_plugin(AudioPlugin::mock()).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_tone(world, 40);
    let e = world
        .spawn(AudioPlayer {
            despawn_on_finish: true,
            ..AudioPlayer::new(clip)
        })
        .id();
    app.step_fixed_simulation(STEP).unwrap();
    assert_eq!(state(app.world(), e), PlaybackState::Idle);
    app.step_fixed(STEP).unwrap();
    let position = app.world().get::<AudioPlayback>(e).unwrap().position();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    for _ in 0..3 {
        app.restore_fixed_timeline(&checkpoint).unwrap();
        app.step_fixed_simulation(Duration::from_secs(1)).unwrap();
        assert_eq!(state(app.world(), e), PlaybackState::Playing);
        assert_eq!(
            app.world().get::<AudioPlayback>(e).unwrap().position(),
            position
        );
    }
    app.step_fixed(Duration::from_secs(1)).unwrap();
    assert!(app.world().get_entity(e).is_err());
}
