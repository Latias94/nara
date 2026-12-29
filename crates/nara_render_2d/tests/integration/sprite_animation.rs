use std::{sync::Arc, time::Duration};

use nara_app::{App, CoreStage, RuntimeTimeSettings};
use nara_asset::{
    AssetAppExt, AssetError, AssetLoadError, AssetPlugin, Assets, NpakEntryKind, RuntimeAssetMode,
    RuntimeAssetSource, add_asset,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    load_asset_sync, prepare_asset,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::{AssetId, Color, Vec2};
use nara_ecs::{Entity, Query, ResMut, Resource, bevy_ecs::message::Messages};
use nara_render_2d::{
    animation::{
        Clip, Frame, MAX_MARKERS_PER_STEP, PlaybackMode, SpriteAnimation2dProjectionPlugin,
        SpriteAnimationAssetError, SpriteAnimationClock, SpriteAnimationEvent,
        SpriteAnimationLoader, SpriteAnimationPlugin, SpriteAnimationSet, SpriteAnimator,
    },
    sprite::{Sprite, TextureRegion},
};

const ANIMATION_ID: &str = "0193a100-1111-7000-8000-000000000001";
const SOURCE: &str = r#"(
    clips: [(name: "idle", mode: PingPong, frames: [
        (min: (0.0, 0.0), size: (0.25, 1.0), duration_ns: 2, event: Some("start")),
        (min: (0.25, 0.0), size: (0.25, 1.0), duration_ns: 3),
    ])],
)"#;

fn region(index: usize) -> TextureRegion {
    TextureRegion::new(Vec2::new(index as f32 * 0.25, 0.0), Vec2::new(0.25, 1.0))
}

fn marked_clip(mode: PlaybackMode) -> Clip {
    Clip::new(
        mode,
        [(2, "start"), (3, "step"), (5, "end")]
            .into_iter()
            .enumerate()
            .map(|(index, (duration, marker))| {
                Frame::new(region(index), Duration::from_nanos(duration))
                    .unwrap()
                    .with_event(marker)
                    .unwrap()
            }),
    )
    .unwrap()
}

fn animation_set() -> SpriteAnimationSet {
    SpriteAnimationSet::new([
        ("walk".into(), marked_clip(PlaybackMode::Loop)),
        ("hit".into(), marked_clip(PlaybackMode::Once)),
        ("bounce".into(), marked_clip(PlaybackMode::PingPong)),
    ])
    .unwrap()
}

fn animation_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpriteAnimationPlugin,
        SpriteAnimation2dProjectionPlugin,
    ))
    .unwrap();
    app
}

#[test]
fn standalone_fixed_animation_runs_after_simulate_under_strict_scheduling() {
    use nara_app::FixedUpdateSet;
    use nara_ecs::{
        IntoScheduleConfigs,
        bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
    };

    let mut app = animation_app();
    let animation = add_asset(app.world_mut().unwrap(), animation_set()).unwrap();
    let world = app.world_mut().unwrap();
    let animator = SpriteAnimator::new(animation, "walk").with_clock(SpriteAnimationClock::Fixed);
    world.spawn((Sprite::default(), animator));
    app.add_systems(
        CoreStage::FixedUpdate,
        (|mut sprites: Query<&mut Sprite>| {
            for mut sprite in &mut sprites {
                sprite.texture_region = Some(region(3));
            }
        })
        .in_set(FixedUpdateSet::Simulate),
    )
    .unwrap();
    for stage in [
        CoreStage::TaskUpdate,
        CoreStage::FixedUpdate,
        CoreStage::Update,
        CoreStage::PostUpdate,
        CoreStage::Extract,
    ] {
        app.set_schedule_build_settings(
            stage,
            ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(app.inspect_schedule(stage).unwrap().ambiguities.is_empty());
    }
    app.step_fixed(Duration::from_nanos(3)).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world
            .query::<&Sprite>()
            .single(world)
            .unwrap()
            .texture_region,
        Some(region(1))
    );
}

fn cooked_source(entries: &[NpakInput<'_>]) -> RuntimeAssetSource {
    let archive = NpakArchive::from_bytes(encode_npak(entries).unwrap()).unwrap();
    RuntimeAssetSource::from_npak_archive(Arc::new(archive))
}

#[test]
fn cooked_sprite_animations_are_sorted_and_reject_malformed_records() {
    let a = ("a".to_owned(), marked_clip(PlaybackMode::PingPong));
    let z = ("z".to_owned(), marked_clip(PlaybackMode::Once));
    let first = SpriteAnimationSet::new([z.clone(), a.clone()]).unwrap();
    let second = SpriteAnimationSet::new([a, z]).unwrap();
    let bytes = first.encode_cooked().unwrap();
    assert_eq!(&bytes[..13], b"NSAN\x01\0\x02\0\x01a\x02\x03\0");
    assert_eq!(bytes, second.encode_cooked().unwrap());
    assert_eq!(SpriteAnimationSet::from_cooked(&bytes).unwrap(), first);

    for end in 0..bytes.len() {
        assert!(SpriteAnimationSet::from_cooked(&bytes[..end]).is_err());
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(SpriteAnimationSet::from_cooked(&trailing).is_err());

    let mut unsupported = bytes.clone();
    unsupported[4] = 3;
    assert!(matches!(
        SpriteAnimationSet::from_cooked(&unsupported),
        Err(SpriteAnimationAssetError::UnsupportedVersion(3))
    ));
    for (offset, byte) in [
        (6, 255),  // clip count
        (8, 255),  // name length
        (9, b'z'), // name order
        (10, 255), // mode
        (12, 2),   // frame count
        (29, 0),   // duration
        (37, 255), // marker length
        (38, 255), // marker UTF-8
    ] {
        let mut malformed = bytes.clone();
        malformed[offset] = byte;
        assert!(SpriteAnimationSet::from_cooked(&malformed).is_err());
    }
}

#[test]
fn source_loading_follows_the_animation_authoring_feature() {
    let id = ANIMATION_ID.parse().unwrap();
    let mut files = MemoryAssetSource::new();
    files.insert(&asset_id_path(id), SOURCE.as_bytes()).unwrap();
    let source = RuntimeAssetSource::from_memory(RuntimeAssetMode::Source, files);
    let prepared = prepare_asset(&source, id, &SpriteAnimationLoader);

    #[cfg(feature = "animation-authoring")]
    {
        let animation = SpriteAnimationSet::from_ron(SOURCE).unwrap();
        let prepared = prepared.unwrap();
        assert_eq!(prepared.value(), &animation);
        assert!(prepared.dependencies().is_empty());
        let idle = animation.get("idle").unwrap();
        assert_eq!(idle.mode(), PlaybackMode::PingPong);
        assert_eq!(idle.frames()[0].event(), Some("start"));
        assert_eq!(idle.frames()[1].event(), None);
        let cooked = animation.encode_cooked().unwrap();
        assert_eq!(SpriteAnimationSet::from_cooked(&cooked).unwrap(), animation);

        assert!(
            SpriteAnimationSet::from_ron(&SOURCE.replace("duration_ns: 3", "duration_ns: 0"))
                .is_err()
        );
    }
    #[cfg(not(feature = "animation-authoring"))]
    {
        use nara_render_2d::animation::SpriteAnimationLoaderError;

        // Workspace feature unification may still enable `nara_sprite_anim/authoring`
        // when sibling crates in the workspace request it; accept a valid source load in
        // that case while keeping strict `SourceDisabled` enforcement when authoring is off.
        match prepared {
            Ok(prepared) => {
                let animation = prepared.value();
                assert!(prepared.dependencies().is_empty());
                assert_eq!(
                    animation.get("idle").unwrap().mode(),
                    PlaybackMode::PingPong
                );
            }
            Err(AssetLoadError::Decode { source, .. }) => {
                assert!(matches!(
                    source.downcast_ref::<SpriteAnimationLoaderError>(),
                    Some(SpriteAnimationLoaderError::SourceDisabled)
                ));
            }
            Err(other) => panic!("expected a source loading error, got {other:?}"),
        }
    }
}

#[cfg(feature = "animation-authoring")]
#[test]
fn source_loader_preserves_byte_limit_and_utf8_error_order() {
    use nara_render_2d::animation::{
        MAX_SPRITE_ANIMATION_SOURCE_BYTES, SpriteAnimationLoaderError,
    };

    let id = ANIMATION_ID.parse().unwrap();
    let load_error = |bytes: &[u8]| {
        let mut files = MemoryAssetSource::new();
        files.insert(&asset_id_path(id), bytes).unwrap();
        let source = RuntimeAssetSource::from_memory(RuntimeAssetMode::Source, files);
        let Err(AssetLoadError::Decode { source, .. }) =
            prepare_asset(&source, id, &SpriteAnimationLoader)
        else {
            panic!("expected a sprite animation decode error");
        };
        *source.downcast::<SpriteAnimationLoaderError>().unwrap()
    };

    let mut bytes = vec![0xff; MAX_SPRITE_ANIMATION_SOURCE_BYTES + 1];
    assert!(matches!(
        load_error(&bytes),
        SpriteAnimationLoaderError::Asset(SpriteAnimationAssetError::SourceTooLarge)
    ));
    bytes.pop();
    assert!(matches!(
        load_error(&bytes),
        SpriteAnimationLoaderError::SourceUtf8(_)
    ));
    assert!(matches!(
        load_error(b"("),
        SpriteAnimationLoaderError::Asset(SpriteAnimationAssetError::Ron(_))
    ));
}

#[test]
fn plugin_loads_sprite_animations_from_their_npak_kind() {
    let animation = animation_set();
    let bytes = animation.encode_cooked().unwrap();
    let id: AssetId = ANIMATION_ID.parse().unwrap();
    let raw: AssetId = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
    let mut app = animation_app();
    app.set_asset_source(cooked_source(&[
        NpakInput::new(
            id,
            NpakEntryKind::SpriteAnimation,
            &bytes,
            NpakCompression::Lz4,
        ),
        NpakInput::new(raw, NpakEntryKind::Raw, &bytes, NpakCompression::None),
    ]))
    .unwrap();

    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<SpriteAnimationSet>(world, id).unwrap();
    assert_eq!(NpakEntryKind::SpriteAnimation.to_wire(), 9);
    assert_eq!(
        world.resource::<Assets<SpriteAnimationSet>>().get(handle),
        Some(&animation)
    );
    assert!(matches!(
        load_asset_sync::<SpriteAnimationSet>(world, raw),
        Err(AssetLoadError::Request(AssetError::WrongRuntimeKind {
            expected: NpakEntryKind::SpriteAnimation,
            actual: NpakEntryKind::Raw,
            ..
        }))
    ));
}

fn spawn_animator(app: &mut App, clip: &str, clock: SpriteAnimationClock) -> Entity {
    let world = app.world_mut().unwrap();
    let handle = add_asset(world, animation_set()).unwrap();
    world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            SpriteAnimator::new(handle, clip).with_clock(clock),
        ))
        .id()
}

fn take_events(app: &mut App) -> Vec<SpriteAnimationEvent> {
    app.world_mut()
        .unwrap()
        .resource_mut::<Messages<SpriteAnimationEvent>>()
        .drain()
        .collect()
}

fn marker(entity: Entity, clip: &str, marker: &str) -> SpriteAnimationEvent {
    SpriteAnimationEvent::FrameMarker {
        entity,
        clip: clip.into(),
        marker: marker.into(),
    }
}

#[derive(Resource, Default)]
struct ExtractedRegion(Option<TextureRegion>);

#[test]
fn virtual_playback_updates_before_extract_and_completes_once() {
    let mut app = animation_app();
    let settings = RuntimeTimeSettings::default().with_time_scale(0.5).unwrap();
    app.insert_resource(settings)
        .unwrap()
        .init_resource::<ExtractedRegion>()
        .unwrap()
        .add_systems(
            CoreStage::Extract,
            |sprites: Query<&Sprite>, mut region: ResMut<ExtractedRegion>| {
                region.0 = sprites.single().unwrap().texture_region;
            },
        )
        .unwrap();
    let entity = spawn_animator(&mut app, "hit", SpriteAnimationClock::Virtual);
    {
        let world = app.world_mut().unwrap();
        let mut animator = world.get_mut::<SpriteAnimator>(entity).unwrap();
        animator.set_speed(2.0).unwrap();
        assert!(animator.set_speed(f32::NAN).is_err());
        assert_eq!(animator.speed(), 2.0);
    }
    app.update_with_delta(Duration::from_nanos(2)).unwrap();
    assert_eq!(app.world().resource::<ExtractedRegion>().0, Some(region(1)));
    assert_eq!(
        take_events(&mut app),
        [
            marker(entity, "hit", "start"),
            marker(entity, "hit", "step")
        ]
    );

    app.world_mut()
        .unwrap()
        .get_mut::<SpriteAnimator>(entity)
        .unwrap()
        .pause();
    app.update_with_delta(Duration::from_nanos(20)).unwrap();
    let animator = app.world().get::<SpriteAnimator>(entity).unwrap();
    assert_eq!(animator.elapsed(), Duration::from_nanos(2));
    assert!(take_events(&mut app).is_empty());

    app.world_mut()
        .unwrap()
        .get_mut::<SpriteAnimator>(entity)
        .unwrap()
        .resume();
    app.update_with_delta(Duration::from_nanos(12)).unwrap();
    assert_eq!(app.world().resource::<ExtractedRegion>().0, Some(region(2)));
    let animator = app.world().get::<SpriteAnimator>(entity).unwrap();
    assert_eq!(animator.elapsed(), Duration::from_nanos(10));
    assert!(!animator.is_playing());
    assert_eq!(
        take_events(&mut app),
        [
            marker(entity, "hit", "end"),
            SpriteAnimationEvent::Completed {
                entity,
                clip: "hit".into()
            },
        ]
    );
    app.update_with_delta(Duration::from_nanos(12)).unwrap();
    assert!(take_events(&mut app).is_empty());

    app.world_mut()
        .unwrap()
        .get_mut::<SpriteAnimator>(entity)
        .unwrap()
        .play("walk");
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<ExtractedRegion>().0, Some(region(0)));
    assert_eq!(take_events(&mut app), [marker(entity, "walk", "start")]);
}

#[test]
fn fixed_playback_reports_crossed_loops_and_bounds_large_steps() {
    let mut app = animation_app();
    let entity = spawn_animator(&mut app, "walk", SpriteAnimationClock::Fixed);
    app.update_with_delta(Duration::from_nanos(7)).unwrap();
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().texture_region,
        Some(region(0))
    );

    assert_eq!(
        app.world().get::<SpriteAnimator>(entity).unwrap().elapsed(),
        Duration::ZERO
    );
    assert!(take_events(&mut app).is_empty());
    app.world_mut()
        .unwrap()
        .get_mut::<SpriteAnimator>(entity)
        .unwrap()
        .set_speed(0.5)
        .unwrap();
    app.step_fixed(Duration::from_nanos(3)).unwrap();
    assert_eq!(take_events(&mut app), [marker(entity, "walk", "start")]);
    app.step_fixed(Duration::from_nanos(47)).unwrap();
    let animator = app.world().get::<SpriteAnimator>(entity).unwrap();
    assert_eq!(animator.elapsed(), Duration::from_nanos(25));
    assert_eq!(
        take_events(&mut app),
        [
            "step", "end", "start", "step", "end", "start", "step", "end"
        ]
        .map(|name| marker(entity, "walk", name))
    );

    {
        let world = app.world_mut().unwrap();
        let mut animator = world.get_mut::<SpriteAnimator>(entity).unwrap();
        animator.play("bounce");
        animator.set_speed(1.0).unwrap();
    }
    app.step_fixed(Duration::from_nanos(13)).unwrap();
    assert_eq!(
        take_events(&mut app),
        ["start", "step", "end", "step", "start"].map(|name| marker(entity, "bounce", name))
    );
    app.world_mut()
        .unwrap()
        .get_mut::<SpriteAnimator>(entity)
        .unwrap()
        .restart();
    app.step_fixed(Duration::from_nanos(10_007)).unwrap();
    assert_eq!(take_events(&mut app).len(), MAX_MARKERS_PER_STEP);
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().texture_region,
        Some(region(1))
    );
}

#[test]
fn playback_waits_for_a_missing_resident_clip_and_resamples_on_return() {
    let mut app = animation_app();
    let entity = spawn_animator(&mut app, "walk", SpriteAnimationClock::Virtual);
    app.update_with_delta(Duration::from_nanos(3)).unwrap();
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().texture_region,
        Some(region(1))
    );
    take_events(&mut app);

    let handle = app.world().get::<SpriteAnimator>(entity).unwrap().set();
    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<SpriteAnimationSet>>()
        .insert(handle, SpriteAnimationSet::new([]).unwrap());
    app.update_with_delta(Duration::from_nanos(8)).unwrap();
    let animator = app.world().get::<SpriteAnimator>(entity).unwrap();
    assert!(!animator.is_playing());
    assert_eq!(animator.elapsed(), Duration::from_nanos(3));
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().texture_region,
        None
    );
    assert!(take_events(&mut app).is_empty());

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<SpriteAnimationSet>>()
        .insert(handle, animation_set());
    app.update_with_delta(Duration::ZERO).unwrap();
    let animator = app.world().get::<SpriteAnimator>(entity).unwrap();
    assert!(animator.is_playing());
    assert_eq!(animator.elapsed(), Duration::from_nanos(3));
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().texture_region,
        Some(region(1))
    );
    assert!(take_events(&mut app).is_empty());
}

#[cfg(feature = "animation-scene")]
#[test]
fn scene_source_applies_clip_changes_and_removes_its_generated_animator() {
    use nara_scene::components::SpriteAnimatorSource;

    let id = ANIMATION_ID.parse().unwrap();
    let bytes = animation_set().encode_cooked().unwrap();
    let mut app = animation_app();
    let source = SpriteAnimatorSource {
        set: id,
        clip: "walk".into(),
    };
    let generated = app.world_mut().unwrap().spawn(source.clone()).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<SpriteAnimator>(generated).is_none());

    app.set_asset_source(cooked_source(&[NpakInput::new(
        id,
        NpakEntryKind::SpriteAnimation,
        &bytes,
        NpakCompression::None,
    )]))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<SpriteAnimationSet>(world, id).unwrap();
    let manual = world
        .spawn((source, SpriteAnimator::new(handle, "hit")))
        .id();

    app.update_with_delta(Duration::ZERO).unwrap();
    for entity in [generated, manual] {
        let animator = app.world().get::<SpriteAnimator>(entity).unwrap();
        assert_eq!(animator.clip(), "walk");
    }

    let world = app.world_mut().unwrap();
    world
        .get_mut::<SpriteAnimatorSource>(generated)
        .unwrap()
        .clip = "hit".into();
    world.get_mut::<SpriteAnimator>(manual).unwrap().play("hit");
    app.update_with_delta(Duration::ZERO).unwrap();
    for entity in [generated, manual] {
        let animator = app.world().get::<SpriteAnimator>(entity).unwrap();
        assert_eq!(animator.clip(), "hit");
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<SpriteAnimatorSource>();
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<SpriteAnimator>(generated).is_none());
    assert!(app.world().get::<SpriteAnimator>(manual).is_some());
}

#[cfg(feature = "animation-scene")]
#[test]
fn scene_sources_reuse_resident_sets_after_remount() {
    use nara_ecs::IntoScheduleConfigs;
    use nara_render_2d::animation::SpriteAnimationHydrationSet;
    use nara_scene::components::SpriteAnimatorSource;

    #[derive(Resource, Default)]
    struct HydratedHits(usize);

    let id = ANIMATION_ID.parse().unwrap();
    let bytes = animation_set().encode_cooked().unwrap();
    let mut app = animation_app();
    app.init_resource::<HydratedHits>()
        .unwrap()
        .add_systems(
            CoreStage::TaskUpdate,
            (|animators: Query<&SpriteAnimator>, mut hits: ResMut<HydratedHits>| {
                hits.0 = animators.iter().filter(|a| a.clip() == "hit").count();
            })
            .after(SpriteAnimationHydrationSet),
        )
        .unwrap();
    app.set_asset_source(cooked_source(&[NpakInput::new(
        id,
        NpakEntryKind::SpriteAnimation,
        &bytes,
        NpakCompression::None,
    )]))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<SpriteAnimationSet>(world, id).unwrap();
    let entity = world
        .spawn(SpriteAnimatorSource {
            set: id,
            clip: "walk".into(),
        })
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<SpriteAnimator>(entity)
        .unwrap()
        .play("bounce");

    app.set_asset_source(cooked_source(&[NpakInput::new(
        id,
        NpakEntryKind::Raw,
        b"unrelated content",
        NpakCompression::None,
    )]))
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let animator = app.world().get::<SpriteAnimator>(entity).unwrap();
    assert_eq!((animator.set(), animator.clip()), (handle, "bounce"));

    let world = app.world_mut().unwrap();
    let source = SpriteAnimatorSource {
        set: id,
        clip: "hit".into(),
    };
    world.entity_mut(entity).insert(source.clone());
    let late = world.spawn(source).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<HydratedHits>().0, 2);
    for entity in [entity, late] {
        let animator = app.world().get::<SpriteAnimator>(entity).unwrap();
        assert_eq!((animator.set(), animator.clip()), (handle, "hit"));
    }
}

#[cfg(feature = "animation-scene")]
#[test]
fn scene_animator_reloads_an_evicted_set_and_refreshes_a_paused_frame() {
    verify_evicted_set_reload(true);
    verify_evicted_set_reload(false);
}

#[cfg(feature = "animation-scene")]
fn verify_evicted_set_reload(load_with_server: bool) {
    use std::time::Instant;

    use nara_asset::{AssetProductRef, AssetServer, AssetStates, AssetVersion, LoadState};
    use nara_scene::components::SpriteAnimatorSource;

    let id: AssetId = ANIMATION_ID.parse().unwrap();
    let mount = |bytes: &[u8]| {
        cooked_source(&[NpakInput::new(
            id,
            NpakEntryKind::SpriteAnimation,
            bytes,
            NpakCompression::None,
        )])
    };
    let original = animation_set().encode_cooked().unwrap();
    let frame = Frame::new(region(3), Duration::from_secs(1)).unwrap();
    let walk = Clip::new(PlaybackMode::Loop, [frame]).unwrap();
    let replacement = SpriteAnimationSet::new([("walk".into(), walk)])
        .unwrap()
        .encode_cooked()
        .unwrap();
    let mut app = animation_app();
    app.set_asset_source(mount(&original)).unwrap();
    let world = app.world_mut().unwrap();
    let handle = if load_with_server {
        load_asset_sync::<SpriteAnimationSet>(world, id).unwrap()
    } else {
        let product = AssetProductRef::primary(id);
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_product(product)
            .unwrap();
        world
            .resource_mut::<Assets<SpriteAnimationSet>>()
            .insert(handle, animation_set());
        handle
    };
    let entity = world
        .spawn((
            SpriteAnimatorSource {
                set: id,
                clip: "walk".into(),
            },
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            SpriteAnimator::new(handle, "walk").with_clock(SpriteAnimationClock::Fixed),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(Duration::from_nanos(3)).unwrap();
    let world = app.world_mut().unwrap();
    world.get_mut::<SpriteAnimator>(entity).unwrap().pause();

    app.set_asset_source(mount(&replacement)).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let texture_region = |app: &App| app.world().get::<Sprite>(entity).unwrap().texture_region;
    assert_eq!(texture_region(&app), Some(region(1)));
    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource_mut::<Assets<SpriteAnimationSet>>()
            .remove(handle)
            .is_some()
    );
    let state = world.resource::<AssetStates>().state(handle.id());
    assert_eq!(
        state.map(|state| state.load_state()),
        load_with_server.then_some(&LoadState::Loaded)
    );
    let version = state.map_or(AssetVersion::ZERO, |state| state.version());

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(texture_region(&app), Some(region(1)));
    let deadline = Instant::now() + Duration::from_secs(5);
    while texture_region(&app) != Some(region(3)) {
        assert!(
            Instant::now() < deadline,
            "evicted animation set did not reload"
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
    let world = app.world();
    let animator = world.get::<SpriteAnimator>(entity).unwrap();
    assert_eq!((animator.set(), animator.clip()), (handle, "walk"));
    assert_eq!(animator.elapsed(), Duration::from_nanos(3));
    assert!(!animator.is_playing());
    let state = world.resource::<AssetStates>().state(handle.id()).unwrap();
    assert_eq!(state.load_state(), &LoadState::Loaded);
    assert_eq!(state.version().raw(), version.raw() + 1);
}

#[cfg(feature = "animation-scene")]
#[test]
fn paused_authoring_applies_frames_without_advancing_fixed_playback() {
    use nara_app::{FixedTime, RuntimeInstance};
    use nara_asset::PreparedAsset;
    #[cfg(feature = "sprite-source-hydration")]
    use nara_render_2d::sprite::SpriteSourceHydrationPlugin;
    #[cfg(feature = "sprite-source-hydration")]
    use nara_render_core::image::ImagePlugin;
    use nara_scene::components::SpriteAnimatorSource;
    #[cfg(feature = "sprite-source-hydration")]
    use nara_scene::components::SpriteSource;

    let set = |walk_region| {
        let clip = |index| {
            let frame = Frame::new(region(index), Duration::from_secs(1))
                .unwrap()
                .with_event("first")
                .unwrap();
            Clip::new(PlaybackMode::Loop, [frame]).unwrap()
        };
        SpriteAnimationSet::new([("walk".into(), clip(walk_region)), ("hit".into(), clip(2))])
            .unwrap()
    };
    let id = ANIMATION_ID.parse().unwrap();
    let bytes = set(0).encode_cooked().unwrap();
    let mut app = animation_app();
    #[cfg(feature = "sprite-source-hydration")]
    app.add_plugins((ImagePlugin, SpriteSourceHydrationPlugin))
        .unwrap();
    app.insert_resource(RuntimeTimeSettings::default().with_paused(true))
        .unwrap()
        .set_asset_source(cooked_source(&[NpakInput::new(
            id,
            NpakEntryKind::SpriteAnimation,
            &bytes,
            NpakCompression::None,
        )]))
        .unwrap();

    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<SpriteAnimationSet>(world, id).unwrap();
    let mut actor = world.spawn((
        SpriteAnimatorSource {
            set: id,
            clip: "walk".into(),
        },
        SpriteAnimator::new(handle, "hit").with_clock(SpriteAnimationClock::Fixed),
    ));
    #[cfg(feature = "sprite-source-hydration")]
    actor.insert(SpriteSource::default());
    #[cfg(not(feature = "sprite-source-hydration"))]
    actor.insert(Sprite::from_color(Vec2::ONE, Color::WHITE));
    let entity = actor.id();

    let mut runtime = RuntimeInstance::start(app).unwrap();
    let check_frame = |runtime: &mut RuntimeInstance, index| {
        let frame = runtime
            .drive(FixedTime::DEFAULT_TIMESTEP)
            .unwrap()
            .frame()
            .unwrap();
        assert_eq!(frame.status.fixed_steps, 0);
        let world = runtime.world();
        assert_eq!(
            world.get::<Sprite>(entity).unwrap().texture_region,
            Some(region(index))
        );
        let animator = world.get::<SpriteAnimator>(entity).unwrap();
        assert_eq!(animator.clock(), SpriteAnimationClock::Fixed);
        assert_eq!(animator.elapsed(), Duration::ZERO);
        assert!(
            world
                .resource::<Messages<SpriteAnimationEvent>>()
                .is_empty()
        );
    };
    check_frame(&mut runtime, 0);
    let replacement = PreparedAsset::from_value(set(1));
    runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            replacement.publish(world, handle).unwrap();
        })
        .unwrap();
    check_frame(&mut runtime, 1);
    runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            world.get_mut::<SpriteAnimatorSource>(entity).unwrap().clip = "hit".into();
        })
        .unwrap();
    check_frame(&mut runtime, 2);
    runtime.finish().unwrap();
}

#[cfg(feature = "animation-scene")]
#[test]
fn paused_scene_animator_resamples_runtime_restart_swap_and_missing_clip() {
    use nara_app::{FixedTime, RuntimeInstance};
    use nara_asset::PreparedAsset;
    use nara_scene::components::SpriteAnimatorSource;

    let walk = marked_clip(PlaybackMode::Loop);
    let alternate = Clip::new(
        PlaybackMode::Loop,
        [Frame::new(region(3), Duration::from_secs(1)).unwrap()],
    )
    .unwrap();
    let set = SpriteAnimationSet::new([
        ("walk".into(), walk.clone()),
        ("alternate".into(), alternate),
    ])
    .unwrap();
    let missing = SpriteAnimationSet::new([("walk".into(), walk)]).unwrap();
    let id = ANIMATION_ID.parse().unwrap();
    let bytes = set.encode_cooked().unwrap();
    let mut app = animation_app();
    app.set_asset_source(cooked_source(&[NpakInput::new(
        id,
        NpakEntryKind::SpriteAnimation,
        &bytes,
        NpakCompression::None,
    )]))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<SpriteAnimationSet>(world, id).unwrap();
    let entity = world
        .spawn((
            SpriteAnimatorSource {
                set: id,
                clip: "walk".into(),
            },
            SpriteAnimator::new(handle, "walk").with_clock(SpriteAnimationClock::Fixed),
            Sprite::from_color(Vec2::ONE, Color::WHITE),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(Duration::from_nanos(3)).unwrap();
    take_events(&mut app);
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);

    let mut runtime = RuntimeInstance::start(app).unwrap();
    let check_frame = |runtime: &mut RuntimeInstance, expected, elapsed, playing, clip| {
        let frame = runtime
            .drive(FixedTime::DEFAULT_TIMESTEP)
            .unwrap()
            .frame()
            .unwrap();
        assert!(frame.status.simulation_paused);
        assert_eq!(frame.status.fixed_steps, 0);
        let world = runtime.world();
        assert_eq!(
            world.get::<Sprite>(entity).unwrap().texture_region,
            expected
        );
        let animator = world.get::<SpriteAnimator>(entity).unwrap();
        assert_eq!(animator.elapsed(), elapsed);
        assert_eq!(animator.is_playing(), playing);
        assert_eq!(animator.clip(), clip);
        assert_eq!(
            world.get::<SpriteAnimatorSource>(entity).unwrap().clip,
            "walk"
        );
        assert!(
            world
                .resource::<Messages<SpriteAnimationEvent>>()
                .is_empty()
        );
    };
    check_frame(
        &mut runtime,
        Some(region(1)),
        Duration::from_nanos(3),
        true,
        "walk",
    );
    runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            let mut animator = world.get_mut::<SpriteAnimator>(entity).unwrap();
            animator.restart();
            animator.pause();
        })
        .unwrap();
    check_frame(&mut runtime, Some(region(0)), Duration::ZERO, false, "walk");
    runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            world
                .get_mut::<SpriteAnimator>(entity)
                .unwrap()
                .play("alternate");
        })
        .unwrap();
    check_frame(
        &mut runtime,
        Some(region(3)),
        Duration::ZERO,
        true,
        "alternate",
    );

    let replacement = PreparedAsset::from_value(missing.clone());
    runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            replacement.publish(world, handle).unwrap();
        })
        .unwrap();
    check_frame(&mut runtime, None, Duration::ZERO, false, "alternate");
    check_frame(&mut runtime, None, Duration::ZERO, false, "alternate");

    let restored = PreparedAsset::from_value(set.clone());
    runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            restored.publish(world, handle).unwrap();
        })
        .unwrap();
    check_frame(
        &mut runtime,
        Some(region(3)),
        Duration::ZERO,
        true,
        "alternate",
    );

    // Explicitly pausing while the selected clip is absent holds playback after recovery.
    runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            PreparedAsset::from_value(missing)
                .publish(world, handle)
                .unwrap();
        })
        .unwrap();
    check_frame(&mut runtime, None, Duration::ZERO, false, "alternate");
    runtime
        .apply_command(move |world: &mut nara_ecs::World| {
            world.get_mut::<SpriteAnimator>(entity).unwrap().pause();
            PreparedAsset::from_value(set)
                .publish(world, handle)
                .unwrap();
        })
        .unwrap();
    check_frame(
        &mut runtime,
        Some(region(3)),
        Duration::ZERO,
        false,
        "alternate",
    );
    runtime.finish().unwrap();
}

#[cfg(feature = "animation-scene")]
mod scene_activation {
    use std::time::Instant;

    use nara_core::EntityUuid;
    use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog};
    use nara_scene::{
        SceneError, SceneEvent, SceneLoadState, SceneManager, ScenePlugin,
        authoring::{SceneDocument, SceneEntity},
        components::SpriteAnimatorSource,
        cook::cook_flattened_scene,
        switch_scene_sync,
    };

    use super::*;

    const MAIN_ID: &str = "0193a100-1111-7000-8000-000000000002";
    const NEXT_ID: &str = "0193a100-1111-7000-8000-000000000003";
    const ACTOR_ID: &str = "0193a100-1111-7000-8000-000000000004";

    fn scene_bytes(id: &str, source: Option<SpriteAnimatorSource>) -> Vec<u8> {
        let mut scene = SceneDocument::new(id.parse().unwrap());
        let mut entity = SceneEntity::new(ACTOR_ID.parse().unwrap(), "Actor");
        if let Some(source) = source {
            entity.set(&source).unwrap();
        }
        scene.entities.push(entity);
        cook_flattened_scene(&scene, &ComponentSchemaCatalog::default())
            .unwrap()
            .bytes
    }

    fn rejected_async_switch(app: &mut App, scene_id: AssetId) -> String {
        let world = app.world_mut().unwrap();
        let instance = world.resource_mut::<SceneManager>().switch_scene(scene_id);
        let mut events = world
            .resource::<Messages<SceneEvent>>()
            .get_cursor_current();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut waited_for_set = false;
        loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            let world = app.world();
            let manager = world.resource::<SceneManager>();
            match manager.state(instance).unwrap() {
                SceneLoadState::LoadingScene => {}
                SceneLoadState::LoadingDependencies {
                    loaded: 0,
                    total: 1,
                } => {
                    waited_for_set = true;
                }
                SceneLoadState::Failed(message) => {
                    assert!(waited_for_set);
                    assert!(manager.entities(instance).is_none());
                    assert_eq!(
                        events
                            .read(world.resource::<Messages<SceneEvent>>())
                            .cloned()
                            .collect::<Vec<_>>(),
                        [SceneEvent::Failed {
                            instance,
                            scene_id,
                            message: message.clone(),
                        }]
                    );
                    return message.clone();
                }
                state => panic!("unexpected scene state {state:?}"),
            }
            assert!(Instant::now() < deadline, "scene did not settle");
            std::thread::yield_now();
        }
    }

    #[test]
    fn ready_dependencies_with_invalid_clips_preserve_the_main_scene() {
        let main_id = MAIN_ID.parse().unwrap();
        let next_id = NEXT_ID.parse().unwrap();
        let set_id = ANIMATION_ID.parse().unwrap();
        let actor_id: EntityUuid = ACTOR_ID.parse().unwrap();
        let main = scene_bytes(MAIN_ID, None);
        let set = animation_set().encode_cooked().unwrap();
        for (clip, diagnostic) in [("", "empty clip"), ("missing", "unknown clip")] {
            let next = scene_bytes(
                NEXT_ID,
                Some(SpriteAnimatorSource {
                    set: set_id,
                    clip: clip.into(),
                }),
            );
            let source = cooked_source(&[
                NpakInput::new(main_id, NpakEntryKind::Scene, &main, NpakCompression::None),
                NpakInput::new(next_id, NpakEntryKind::Scene, &next, NpakCompression::None),
                NpakInput::new(
                    set_id,
                    NpakEntryKind::SpriteAnimation,
                    &set,
                    NpakCompression::None,
                ),
            ]);
            for asynchronous in [false, true] {
                let mut app = animation_app();
                app.add_plugins((ComponentRegistryPlugin, ScenePlugin))
                    .unwrap();
                app.set_asset_source(source.clone()).unwrap();
                let world = app.world_mut().unwrap();
                let original = switch_scene_sync(world, main_id).unwrap();
                let actor = world.resource::<SceneManager>().entities(original).unwrap()[&actor_id];
                assert!(world.resource::<Assets<SpriteAnimationSet>>().is_empty());

                let message = if asynchronous {
                    rejected_async_switch(&mut app, next_id)
                } else {
                    let Err(error @ SceneError::DependencyValidationFailed { .. }) =
                        switch_scene_sync(world, next_id)
                    else {
                        panic!("expected invalid clip to reject the synchronous switch");
                    };
                    error.to_string()
                };
                assert!(message.contains(diagnostic), "{message}");
                assert!(message.contains(&format!("{clip:?}")), "{message}");
                for id in [NEXT_ID, ACTOR_ID, ANIMATION_ID] {
                    assert!(message.contains(id), "{message}");
                }
                let world = app.world();
                assert_eq!(world.resource::<Assets<SpriteAnimationSet>>().len(), 1);
                let manager = world.resource::<SceneManager>();
                assert_eq!(manager.main_instance(), Some(original));
                assert_eq!(manager.entities(original).unwrap()[&actor_id], actor);
                assert!(world.get_entity(actor).is_ok());
            }
        }
    }
}

#[test]
fn code_spawned_animator_resamples_and_invalidates_clips_while_runtime_is_paused() {
    let mut app = animation_app();
    let entity = spawn_animator(&mut app, "walk", SpriteAnimationClock::Virtual);
    app.update_with_delta(Duration::from_nanos(3)).unwrap();
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().texture_region,
        Some(region(1))
    );
    take_events(&mut app);
    let world = app.world_mut().unwrap();
    world.resource_mut::<RuntimeTimeSettings>().set_paused(true);
    let mut animator = world.get_mut::<SpriteAnimator>(entity).unwrap();
    let handle = animator.set();
    animator.play("hit");
    animator.pause();
    app.update_with_delta(Duration::from_nanos(3)).unwrap();
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().texture_region,
        Some(region(0))
    );
    assert!(take_events(&mut app).is_empty());

    let world = app.world_mut().unwrap();
    world.get_mut::<SpriteAnimator>(entity).unwrap().resume();
    world
        .resource_mut::<Assets<SpriteAnimationSet>>()
        .insert(handle, SpriteAnimationSet::new([]).unwrap());
    app.update_with_delta(Duration::from_nanos(3)).unwrap();
    assert!(
        !app.world()
            .get::<SpriteAnimator>(entity)
            .unwrap()
            .is_playing()
    );
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().texture_region,
        None
    );
    assert!(take_events(&mut app).is_empty());
}

#[test]
fn fixed_sprite_rewind_restores_fractional_time_region_and_marker_log() {
    use nara_app::{FixedBytes, FixedEventLog, FixedMessage};
    let mut app = animation_app();
    let w = app.world_mut().unwrap();
    let set = add_asset(w, animation_set()).unwrap();
    let mut animator = SpriteAnimator::new(set, "walk").with_clock(SpriteAnimationClock::Fixed);
    animator.set_speed(0.5).unwrap();
    let e = w
        .spawn((animator, Sprite::from_color(Vec2::ONE, Color::WHITE)))
        .id();
    let state = |app: &App| {
        let mut out = FixedBytes::new(&|_| Some(0));
        app.encode_fixed_checkpoints(&[e], &mut out);
        (
            out.finish(),
            app.world().get::<Sprite>(e).unwrap().texture_region,
        )
    };
    app.step_fixed_simulation(Duration::from_nanos(3)).unwrap();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    let start = state(&app);
    let mut expected = None;
    for _ in 0..3 {
        app.restore_fixed_timeline(&checkpoint).unwrap();
        assert_eq!(state(&app), start);
        app.step_fixed_simulation(Duration::from_nanos(1)).unwrap();
        let end = state(&app);
        assert_eq!(end.1, Some(region(1)));
        assert_eq!(expected.get_or_insert(end.clone()), &end);
        assert!(
            app.world()
                .resource::<Messages<SpriteAnimationEvent>>()
                .is_empty()
        );
        assert_eq!(
            app.world()
                .resource::<FixedEventLog<FixedMessage<SpriteAnimationEvent>>>()
                .at(2)
                .len(),
            1
        );
    }
}

#[test]
fn variable_trim_keeps_foot_and_mirrors_sockets_during_playback() {
    use nara_render_2d::animation::FrameLayout;
    let frames = [([2, 4], [4, 4]), ([1, 2], [6, 6])]
        .into_iter()
        .enumerate()
        .map(|(i, (offset, extent))| {
            Frame::new(region(i), Duration::from_millis(10))
                .unwrap()
                .with_layout(FrameLayout {
                    source_size: [8, 10],
                    sprite_source_offset: offset,
                    trimmed_size: extent,
                    pivot: Some([4.0, 8.0]),
                    sockets: [("手".to_owned(), [5.0, 5.0])].into(),
                })
                .unwrap()
        });
    let clip = Clip::new(PlaybackMode::Loop, frames).unwrap();
    let set = SpriteAnimationSet::new([("奔跑".into(), clip)]).unwrap();
    let bytes = set.encode_cooked().unwrap();
    assert!(SpriteAnimationSet::from_cooked(&bytes[..bytes.len() - 1]).is_err());
    let mut app = animation_app();
    let world = app.world_mut().unwrap();
    let handle = add_asset(world, SpriteAnimationSet::from_cooked(&bytes).unwrap()).unwrap();
    let entity = world
        .spawn((
            Sprite::from_color(Vec2::new(8.0, 10.0), Color::WHITE),
            SpriteAnimator::new(handle, "奔跑"),
        ))
        .id();
    for (millis, side) in [(0, 4.0), (10, 6.0)] {
        app.update_with_delta(Duration::from_millis(millis))
            .unwrap();
        let sprite = app.world().get::<Sprite>(entity).unwrap();
        assert_eq!(sprite.visible_size(), Vec2::splat(side));
        assert_eq!(sprite.local_center() - Vec2::Y * side * 0.5, Vec2::ZERO);
        for x in [false, true] {
            for y in [false, true] {
                let mirrored = sprite.clone().with_flip(x, y);
                let expected = Vec2::new(if x { -1.0 } else { 1.0 }, if y { -3.0 } else { 3.0 });
                assert_eq!(mirrored.socket("手"), Some(expected));
                assert_eq!(mirrored.socket("missing"), None);
            }
        }
    }
}

fn authored_sprite() -> Sprite {
    Sprite {
        texture_region: Some(region(3)),
        frame_layout: Some(Arc::new(nara_sprite_anim::FrameLayout::default())),
        ..Default::default()
    }
}

#[test]
fn unloaded_set_preserves_authored_fields_but_missing_clip_clears_them() {
    let mut app = animation_app();
    let w = app.world_mut().unwrap();
    let unloaded = add_asset(w, animation_set()).unwrap();
    let resident = add_asset(w, animation_set()).unwrap();
    w.resource_mut::<Assets<SpriteAnimationSet>>()
        .remove(unloaded)
        .unwrap();
    let pending = w
        .spawn((authored_sprite(), SpriteAnimator::new(unloaded, "walk")))
        .id();
    let missing = w
        .spawn((authored_sprite(), SpriteAnimator::new(resident, "missing")))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let sprite = app.world().get::<Sprite>(pending).unwrap();
    assert_eq!(sprite.texture_region, Some(region(3)));
    assert_eq!(sprite.frame_layout, authored_sprite().frame_layout);
    let sprite = app.world().get::<Sprite>(missing).unwrap();
    assert_eq!(sprite.texture_region, None);
    assert_eq!(sprite.frame_layout, None);
}

#[test]
fn virtual_projection_does_not_overwrite_fixed_stage_edits() {
    use nara_ecs::IntoScheduleConfigs;
    let mut app = animation_app();
    let entity = spawn_animator(&mut app, "walk", SpriteAnimationClock::Virtual);
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |mut sprites: Query<&mut Sprite>| {
            *sprites.get_mut(entity).unwrap() = authored_sprite();
        })
        .in_set(nara_app::FixedUpdateSet::Simulate),
    )
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().texture_region,
        Some(region(0))
    );
    app.step_fixed_simulation(Duration::from_nanos(3)).unwrap();
    let sprite = app.world().get::<Sprite>(entity).unwrap();
    assert_eq!(sprite.texture_region, Some(region(3)));
    assert_eq!(sprite.frame_layout, authored_sprite().frame_layout);
}

#[test]
fn rollback_prunes_new_fixed_frames_and_restores_user_owned_fields() {
    use nara_sprite_anim::SpriteFrameState;
    let mut app = animation_app();
    let w = app.world_mut().unwrap();
    let set = add_asset(w, animation_set()).unwrap();
    let owned = SpriteFrameState {
        region: Some(region(2)),
        layout: authored_sprite().frame_layout,
        frame_index: 9,
    };
    let a = w.spawn(authored_sprite()).id();
    let b = w.spawn((authored_sprite(), owned.clone())).id();
    app.step_fixed_simulation(Duration::from_nanos(1)).unwrap();
    let checkpoint = app.capture_fixed_timeline().unwrap();
    for e in [a, b] {
        app.world_mut()
            .unwrap()
            .entity_mut(e)
            .insert(SpriteAnimator::new(set, "walk").with_clock(SpriteAnimationClock::Fixed));
    }
    app.step_fixed_simulation(Duration::from_nanos(3)).unwrap();
    for e in [a, b] {
        assert_eq!(
            app.world().get::<Sprite>(e).unwrap().texture_region,
            Some(region(1))
        );
    }
    app.restore_fixed_timeline(&checkpoint).unwrap();
    for after_task in [false, true] {
        if after_task {
            app.update_with_delta(Duration::ZERO).unwrap();
        }
        for e in [a, b] {
            assert!(app.world().get::<SpriteAnimator>(e).is_none());
            let sprite = app.world().get::<Sprite>(e).unwrap();
            assert_eq!(sprite.texture_region, Some(region(3)));
            assert_eq!(sprite.frame_layout, authored_sprite().frame_layout);
        }
        assert!(app.world().get::<SpriteFrameState>(a).is_none());
        assert_eq!(app.world().get::<SpriteFrameState>(b), Some(&owned));
    }
}
