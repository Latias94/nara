use nara_animation::timeline::*;

#[cfg(feature = "authoring")]
#[test]
fn spatial_timeline_migration_preserves_target_and_hermite_interpolation() {
    use nara_animation::{KeyframeValue as Value, PropertyTangents};
    use nara_core::Vec2;

    let target = TimelineTarget::Named("sprite".into());
    let keyframes = vec![TimelineKeyframe {
        time_secs: 0.5,
        value: Value::Vec2(Vec2::new(1.0, 2.0)),
        interpolation: TimelineInterpolation::Hermite(Box::new(PropertyTangents {
            incoming: Value::Vec2(Vec2::new(3.0, 4.0)),
            outgoing: Value::Vec2(Vec2::new(5.0, 6.0)),
        })),
    }];
    let source = TimelineSource {
        version: 1,
        duration: 1.0,
        tracks: vec![TimelineTrack::Property {
            target: target.clone(),
            component_type: "nara.Transform2d".into(),
            field_path: "translation".into(),
            keyframes,
        }],
    };
    let migrated = source.migrate_spatial_tracks().unwrap();
    let expected = [
        ("translation.x", 1.0, 3.0, 5.0),
        ("translation.y", 2.0, 4.0, 6.0),
    ]
    .map(
        |(path, value, incoming, outgoing)| TimelineTrack::Property {
            target: target.clone(),
            component_type: "nara.Transform".into(),
            field_path: path.into(),
            keyframes: vec![TimelineKeyframe {
                time_secs: 0.5,
                value: Value::F32(value),
                interpolation: TimelineInterpolation::Hermite(Box::new(PropertyTangents {
                    incoming: Value::F32(incoming),
                    outgoing: Value::F32(outgoing),
                })),
            }],
        },
    );
    assert_eq!(migrated.tracks, expected);
    assert_eq!(migrated.migrate_spatial_tracks().unwrap().tracks, expected);
}

#[cfg(feature = "authoring")]
#[test]
fn spatial_timeline_migration_compiles_overlapping_scale_tracks() {
    use nara_animation::{KeyframeValue as Value, PropertyTangents};
    use nara_core::Vec2;

    let target = TimelineTarget::Named("sprite".into());
    let input = |path: &str, key| TimelineTrack::Property {
        target: target.clone(),
        component_type: "nara.Transform2d".into(),
        field_path: path.into(),
        keyframes: vec![key],
    };
    let explicit = TimelineKeyframe {
        time_secs: 0.25,
        value: Value::F32(9.0),
        interpolation: TimelineInterpolation::Step,
    };
    let whole = TimelineKeyframe {
        time_secs: 0.5,
        value: Value::Vec2(Vec2::new(1.0, 2.0)),
        interpolation: TimelineInterpolation::Hermite(Box::new(PropertyTangents {
            incoming: Value::Vec2(Vec2::new(3.0, 4.0)),
            outgoing: Value::Vec2(Vec2::new(5.0, 6.0)),
        })),
    };
    let source = TimelineSource {
        version: 1,
        duration: 1.0,
        tracks: vec![input("scale.y", explicit.clone()), input("scale", whole)],
    };
    assert!(source.clone().compile().is_ok());
    let migrated = source.migrate_spatial_tracks().unwrap();
    let track = |path: &str, key| TimelineTrack::Property {
        target: target.clone(),
        component_type: "nara.Transform".into(),
        field_path: path.into(),
        keyframes: vec![key],
    };
    assert_eq!(
        migrated.tracks,
        [
            track("scale.y", explicit),
            track(
                "scale.x",
                TimelineKeyframe {
                    time_secs: 0.5,
                    value: Value::F32(1.0),
                    interpolation: TimelineInterpolation::Hermite(Box::new(PropertyTangents {
                        incoming: Value::F32(3.0),
                        outgoing: Value::F32(5.0),
                    })),
                }
            )
        ]
    );
}

#[cfg(any(feature = "cook", feature = "runtime"))]
const CLIP: &str = "4c561f2c-c183-4fb3-9bb3-adc00d426e8a";

#[cfg(feature = "authoring")]
#[test]
fn ron_rejects_unknown_fields_and_checks_the_version_and_order() {
    let valid = r#"(version: 1, duration: 1.0, tracks: [
        Property(target: SelfEntity, component_type: "nara.RenderOrder2d", field_path: "sub_order",
                 keyframes: [(time_secs: 0.0, value: F32(1.0))]),
        Signal(name: "track", markers: [(time_secs: 0.0, name: "start")]),
    ])"#;
    let asset = TimelineSource::from_ron(valid).unwrap().compile().unwrap();
    assert_eq!(asset.duration(), 1.0);
    assert_eq!(asset.tracks().len(), 2);
    for invalid in [
        valid.replace("duration: 1.0", "duration: 1.0, unknown: true"),
        valid.replace("target: SelfEntity", "target: SelfEntity, unknown: true"),
        valid.replace("name: \"start\"", "name: \"start\", unknown: true"),
    ] {
        assert!(matches!(
            TimelineSource::from_ron(&invalid),
            Err(TimelineSourceError::Ron(_))
        ));
    }
    assert!(matches!(
        TimelineSource::from_ron(&valid.replace("version: 1", "version: 2")),
        Err(TimelineSourceError::UnsupportedVersion(2))
    ));
    let unsorted = valid.replace(
        "(time_secs: 0.0, name: \"start\")",
        "(time_secs: 1.0, name: \"end\"), (time_secs: 0.0, name: \"start\")",
    );
    assert!(matches!(
        TimelineSource::from_ron(&unsorted).unwrap().compile(),
        Err(TimelineSourceError::Timeline(TimelineError::InvalidTrack(
            1,
            _
        )))
    ));
}

#[cfg(feature = "cook")]
#[test]
fn importer_writes_ntml_with_exact_deduplicated_audio_dependencies() {
    use nara_asset::{AssetMeta, AssetProductRef, ImportContext, ImporterRegistry, NpakEntryKind};
    let source = format!(
        r#"(version: 1, duration: 1.0, tracks: [
        AudioCue(markers: [
            (time_secs: 0.0, clip: "{CLIP}", bus: "music", volume: 1.0, pitch: 1.0, target: SelfEntity),
            (time_secs: 1.0, clip: "{CLIP}", bus: "music", volume: 0.5, pitch: 1.0, target: Named("actor")),
        ]),
    ])"#
    );
    let mut registry = ImporterRegistry::new();
    register_timeline_importer(&mut registry).unwrap();
    let meta = AssetMeta::from_ron(r#"AssetMeta(id:"05c311a8-cf97-48d8-a56e-70bcab64ec5b", importer:"nara.timeline", settings:())"#).unwrap();
    let bundle = registry
        .import(source.as_bytes(), &ImportContext::new(&meta, "desktop"))
        .unwrap();
    let primary = bundle.primary();
    assert_eq!(primary.kind, NpakEntryKind::Timeline);
    assert_eq!(
        primary.dependencies,
        [AssetProductRef::primary(CLIP.parse().unwrap())]
    );
    let asset = TimelineAsset::from_cooked(&primary.bytes).unwrap();
    assert_eq!(asset.asset_dependencies(), primary.dependencies.as_slice());
}

#[cfg(feature = "cooked")]
#[test]
fn cooked_v1_round_trips_tracks_and_rejects_malformed_records() {
    use nara_animation::{KeyframeValue, PropertyTangents};
    let tracks = vec![
        TimelineTrack::Property {
            target: TimelineTarget::EntityUuid(
                "87ff874b-ee5c-4757-929b-fd069e1c62bf".parse().unwrap(),
            ),
            component_type: "nara.RenderOrder2d".into(),
            field_path: "sub_order".into(),
            keyframes: vec![
                TimelineKeyframe {
                    time_secs: 0.0,
                    value: KeyframeValue::F32(2.0),
                    interpolation: TimelineInterpolation::Hermite(Box::new(PropertyTangents {
                        incoming: KeyframeValue::F32(3.0),
                        outgoing: KeyframeValue::F32(4.0),
                    })),
                },
                TimelineKeyframe {
                    time_secs: 1.0,
                    value: KeyframeValue::F32(1.0),
                    interpolation: TimelineInterpolation::CubicBezier {
                        x1: 0.2,
                        y1: 0.5,
                        x2: 0.5,
                        y2: 1.0,
                    },
                },
            ],
        },
        TimelineTrack::Signal {
            name: "signals".into(),
            markers: vec![SignalMarker {
                time_secs: 1.0,
                name: "ready".into(),
                payload: Some("π".into()),
            }],
        },
        TimelineTrack::AudioCue {
            markers: vec![AudioCueMarker {
                time_secs: 0.5,
                clip: "4c561f2c-c183-4fb3-9bb3-adc00d426e8a".parse().unwrap(),
                bus: "music".into(),
                volume: 1.0,
                pitch: 0.5,
                target: TimelineTarget::SelfEntity,
            }],
        },
        TimelineTrack::Activation {
            target: TimelineTarget::SelfEntity,
            restore_on_stop: true,
            intervals: vec![ActivationInterval {
                start_secs: 0.0,
                end_secs: 0.5,
            }],
        },
        TimelineTrack::CameraCut {
            markers: vec![CameraCutMarker {
                time_secs: 1.0,
                camera: TimelineTarget::Named("cinematic".into()),
                blend_secs: 0.2,
            }],
        },
    ];
    let asset = TimelineAsset::new(1.0, tracks).unwrap();
    let bytes = asset.encode_cooked().unwrap();
    // Frozen output of the original NTML v1 writer, covering every track kind.
    const GOLDEN: &[u8] = &[
        78, 84, 77, 76, 1, 0, 0, 0, 128, 63, 5, 0, 0, 0, 0, 1, 135, 255, 135, 75, 238, 92, 71, 87,
        146, 155, 253, 6, 158, 28, 98, 191, 18, 0, 0, 0, 110, 97, 114, 97, 46, 82, 101, 110, 100,
        101, 114, 79, 114, 100, 101, 114, 50, 100, 9, 0, 0, 0, 115, 117, 98, 95, 111, 114, 100,
        101, 114, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 64, 3, 0, 0, 0, 64, 64, 0, 0, 0, 128, 64, 0,
        0, 128, 63, 0, 0, 0, 128, 63, 2, 205, 204, 76, 62, 0, 0, 0, 63, 0, 0, 0, 63, 0, 0, 128, 63,
        1, 7, 0, 0, 0, 115, 105, 103, 110, 97, 108, 115, 1, 0, 0, 0, 0, 0, 128, 63, 5, 0, 0, 0,
        114, 101, 97, 100, 121, 1, 2, 0, 0, 0, 207, 128, 2, 1, 0, 0, 0, 0, 0, 0, 63, 76, 86, 31,
        44, 193, 131, 79, 179, 155, 179, 173, 192, 13, 66, 110, 138, 5, 0, 0, 0, 109, 117, 115,
        105, 99, 0, 0, 128, 63, 0, 0, 0, 63, 0, 3, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 63, 4, 1,
        0, 0, 0, 0, 0, 128, 63, 2, 9, 0, 0, 0, 99, 105, 110, 101, 109, 97, 116, 105, 99, 205, 204,
        76, 62,
    ];
    assert_eq!(bytes, GOLDEN);
    assert_eq!(&bytes[..6], b"NTML\x01\0");
    let decoded = TimelineAsset::from_cooked(GOLDEN).unwrap();
    assert_eq!(decoded, asset);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    for end in 0..bytes.len() {
        assert!(
            TimelineAsset::from_cooked(&bytes[..end]).is_err(),
            "accepted prefix of {end}"
        );
    }
    let mut invalid = bytes.clone();
    invalid.push(0);
    assert!(matches!(
        TimelineAsset::from_cooked(&invalid),
        Err(TimelineError::InvalidCooked(_))
    ));
    invalid = bytes.clone();
    invalid[4] = 2;
    assert!(matches!(
        TimelineAsset::from_cooked(&invalid),
        Err(TimelineError::UnsupportedVersion(2))
    ));
    invalid = bytes;
    invalid[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        TimelineAsset::from_cooked(&invalid),
        Err(TimelineError::Limit("tracks", _))
    ));

    let one_track =
        TimelineAsset::new(1.0, vec![TimelineTrack::CameraCut { markers: vec![] }]).unwrap();
    let mut oversized_keys = one_track.encode_cooked().unwrap();
    oversized_keys[15..19].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        TimelineAsset::from_cooked(&oversized_keys),
        Err(TimelineError::Limit("keys in one track", _))
    ));
    let oversized_bytes = vec![0; MAX_TIMELINE_COOKED_BYTES + 1];
    assert!(matches!(
        TimelineAsset::from_cooked(&oversized_bytes),
        Err(TimelineError::Limit("cooked bytes", _))
    ));
}

#[cfg(feature = "cooked")]
#[test]
fn rejects_nonfinite_timestamps_and_overlapping_intervals() {
    let activation = |start_secs| TimelineTrack::Activation {
        target: TimelineTarget::SelfEntity,
        intervals: vec![
            ActivationInterval {
                start_secs: 0.0,
                end_secs: 0.5,
            },
            ActivationInterval {
                start_secs,
                end_secs: 1.0,
            },
        ],
        restore_on_stop: false,
    };
    for start in [0.25, -0.1, f32::NAN, f32::INFINITY] {
        assert!(matches!(
            TimelineAsset::new(1.0, vec![activation(start)]),
            Err(TimelineError::InvalidTrack(0, _))
        ));
    }
    assert!(TimelineAsset::new(1.0, vec![activation(0.5)]).is_ok());
}

#[cfg(feature = "runtime")]
mod playback {
    use std::{num::NonZeroU32, time::Duration};

    use nara_animation::{
        AnimationPlugin, KeyframeValue, PreparedPropertyWrite, PropertyAnimationClip,
        PropertyAnimationEvent, PropertyAppliers, PropertyTangents,
    };
    use nara_app::{
        App, CoreStage, FixedMessage, FixedTime, FixedUpdateSet, RuntimeTimeSettings, SimClock,
    };
    use nara_asset::{AssetPlugin, Assets, Handle, add_asset, allocate_anonymous_handle};
    use nara_ecs::{
        Component, Disabled, Entity, IntoScheduleConfigs, Message, MessageReader, Messages, Query,
        Res, ResMut, Resource, bevy_ecs::lifecycle::HookContext, bevy_ecs::world::DeferredWorld,
    };
    use nara_reflect::{ComponentRegistryPlugin, Schema};
    use nara_scene::{
        RegisterSceneComponent, ScenePlugin, SpatialPlugin,
        spatial::{GlobalRenderOrder2d, RenderOrder2d},
    };

    use super::*;

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, AnimationPlugin, TimelinePlugin, SpatialPlugin))
            .unwrap();
        app
    }

    fn signals(markers: &[(f32, &str)]) -> TimelineTrack {
        TimelineTrack::Signal {
            name: "markers".into(),
            markers: markers
                .iter()
                .map(|&(time_secs, name)| SignalMarker {
                    time_secs,
                    name: name.into(),
                    payload: None,
                })
                .collect(),
        }
    }

    fn add(app: &mut App, duration: f32, tracks: Vec<TimelineTrack>) -> Handle<TimelineAsset> {
        add_asset(
            app.world_mut().unwrap(),
            TimelineAsset::new(duration, tracks).unwrap(),
        )
        .unwrap()
    }

    fn fixed(timeline: Handle<TimelineAsset>) -> TimelinePlayer {
        let mut player = TimelinePlayer::new(timeline);
        player.clock = SimClock::Fixed;
        player
    }

    fn messages<M: Message>(app: &mut App) -> Vec<M> {
        app.world_mut()
            .unwrap()
            .resource_mut::<Messages<M>>()
            .drain()
            .collect()
    }

    fn signal_names(app: &mut App) -> Vec<String> {
        messages::<TimelineSignalEvent>(app)
            .into_iter()
            .map(|event| event.marker.name)
            .collect()
    }

    fn read(app: &App, entity: Entity) -> &TimelinePlayer {
        app.world().get::<TimelinePlayer>(entity).unwrap()
    }

    #[test]
    fn forward_and_reverse_loops_visit_both_wrap_endpoints_once() {
        let mut app = app();
        let handle = add(
            &mut app,
            1.0,
            vec![signals(&[(0.0, "start"), (0.25, "cue"), (1.0, "end")])],
        );
        let mut player = fixed(handle);
        player.loop_mode = TimelineLoopMode::Loop;
        let entity = app.world_mut().unwrap().spawn(player).id();
        app.step_fixed(Duration::from_millis(2250)).unwrap();
        assert_eq!(
            signal_names(&mut app),
            ["start", "cue", "end", "start", "cue", "end", "start", "cue"]
        );
        assert_eq!(read(&app, entity).position_secs(), 0.25);
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(entity)
            .unwrap()
            .speed = -1.0;
        app.step_fixed(Duration::from_millis(250)).unwrap();
        assert_eq!(signal_names(&mut app), ["start", "end"]);
        assert_eq!(read(&app, entity).position_secs(), 1.0);
        app.step_fixed(Duration::from_millis(1)).unwrap();
        assert!(signal_names(&mut app).is_empty());
        assert!(messages::<TimelineFinished>(&mut app).is_empty());
    }

    #[test]
    fn negative_ping_pong_and_once_do_not_duplicate_endpoints() {
        let mut app = app();
        let handle = add(
            &mut app,
            1.0,
            vec![signals(&[(0.0, "start"), (0.5, "middle"), (1.0, "end")])],
        );
        let mut player = fixed(handle);
        player.loop_mode = TimelineLoopMode::PingPong;
        player.speed = -1.0;
        let entity = app.world_mut().unwrap().spawn(player).id();
        app.step_fixed(Duration::from_secs(1)).unwrap();
        assert_eq!(signal_names(&mut app), ["end", "middle", "start"]);
        app.step_fixed(Duration::from_millis(500)).unwrap();
        assert_eq!(signal_names(&mut app), ["middle"]);
        let mut player = app
            .world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(entity)
            .unwrap();
        player.loop_mode = TimelineLoopMode::Once;
        player.restart();
        app.step_fixed(Duration::from_secs(1)).unwrap();
        assert_eq!(signal_names(&mut app), ["end", "middle", "start"]);
        assert_eq!(messages::<TimelineFinished>(&mut app).len(), 1);
        app.step_fixed(Duration::from_secs(1)).unwrap();
        assert!(signal_names(&mut app).is_empty());
        assert!(messages::<TimelineFinished>(&mut app).is_empty());
    }

    #[test]
    fn eventful_seek_after_reverse_stop_starts_at_the_public_playhead() {
        let mut app = app();
        let handle = add(
            &mut app,
            1.0,
            vec![signals(&[(0.5, "middle"), (1.0, "end")])],
        );
        let mut player = fixed(handle);
        player.speed = -1.0;
        let entity = app.world_mut().unwrap().spawn(player).id();
        let step = Duration::from_millis(100);
        app.step_fixed(step).unwrap();
        assert_eq!(signal_names(&mut app), ["end"]);
        let mut player = app
            .world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(entity)
            .unwrap();
        player.stop();
        assert_eq!(player.position_secs(), 0.0);
        player.seek(0.25, true);
        app.step_fixed(step).unwrap();
        assert!(signal_names(&mut app).is_empty());
        assert_eq!(read(&app, entity).position_secs(), 0.25);
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(entity)
            .unwrap()
            .seek(0.75, true);
        app.step_fixed(step).unwrap();
        assert_eq!(signal_names(&mut app), ["middle"]);
    }

    #[test]
    fn seek_and_reload_preserve_precise_playhead_without_replaying_markers() {
        let mut app = app();
        let base = 65_536.0;
        let middle = base + 0.007_812_5;
        let end = base + 0.015_625;
        let handle = add(
            &mut app,
            end,
            vec![signals(&[(base, "silent"), (middle, "middle")])],
        );
        let mut player = fixed(handle);
        player.seek(base, false);
        let entity = app.world_mut().unwrap().spawn(player).id();
        let half_ulp = Duration::from_nanos(3_906_250);
        app.step_fixed(half_ulp).unwrap();
        assert!(signal_names(&mut app).is_empty());
        app.step_fixed(half_ulp).unwrap();
        assert!(signal_names(&mut app).is_empty());
        assert_eq!(
            read(&app, entity).position_secs(),
            f64::from(base) + half_ulp.as_secs_f64()
        );
        app.step_fixed(half_ulp).unwrap();
        assert_eq!(signal_names(&mut app), ["middle"]);
        let replacement =
            TimelineAsset::new(end, vec![signals(&[(middle, "edited"), (end, "end")])]).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<TimelineAsset>>()
            .insert(handle, replacement);
        app.step_fixed(half_ulp).unwrap();
        assert!(signal_names(&mut app).is_empty());
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(entity)
            .unwrap()
            .seek(end, true);
        app.step_fixed(half_ulp).unwrap();
        assert_eq!(signal_names(&mut app), ["end"]);
        app.step_fixed(half_ulp).unwrap();
        assert!(signal_names(&mut app).is_empty());
        assert_eq!(messages::<TimelineFinished>(&mut app).len(), 1);
    }

    #[test]
    fn activation_uses_half_open_intervals_and_restores_disabled_players_and_targets() {
        let mut app = app();
        let track = |target| TimelineTrack::Activation {
            target,
            restore_on_stop: true,
            intervals: vec![ActivationInterval {
                start_secs: 0.25,
                end_secs: 0.75,
            }],
        };
        let handle = add(
            &mut app,
            1.0,
            vec![
                track(TimelineTarget::SelfEntity),
                track(TimelineTarget::Named("actor".into())),
            ],
        );
        let mut player = fixed(handle);
        player.speed = -1.0;
        player.seek(0.75, false);
        let world = app.world_mut().unwrap();
        let target = world.spawn(Disabled).id();
        let entity = world
            .spawn((
                player,
                TimelineBindings {
                    named: [("actor".into(), target)].into(),
                    ..TimelineBindings::default()
                },
            ))
            .id();
        let step = Duration::from_millis(250);
        app.step_fixed(step).unwrap();
        assert!(app.world().get::<Disabled>(entity).is_some());
        assert!(app.world().get::<Disabled>(target).is_some());
        assert!(messages::<TimelineActivationEvent>(&mut app).is_empty());
        app.step_fixed(step).unwrap();
        assert!(app.world().get::<Disabled>(entity).is_none());
        assert!(app.world().get::<Disabled>(target).is_none());
        let enter = messages::<TimelineActivationEvent>(&mut app);
        assert_eq!(enter.len(), 2);
        assert!(
            enter
                .iter()
                .all(|event| event.active && event.time_secs == 0.75)
        );
        app.step_fixed(step).unwrap();
        assert!(messages::<TimelineActivationEvent>(&mut app).is_empty());
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(entity)
            .unwrap()
            .stop();
        app.step_fixed(step).unwrap();
        assert!(app.world().get::<Disabled>(entity).is_none());
        assert!(app.world().get::<Disabled>(target).is_some());

        let world = app.world_mut().unwrap();
        world
            .get_mut::<TimelinePlayer>(entity)
            .unwrap()
            .seek(0.5, false);
        app.step_fixed(step).unwrap();
        assert!(app.world().get::<Disabled>(target).is_none());
        let world = app.world_mut().unwrap();
        world.entity_mut(entity).insert(Disabled);
        assert!(world.despawn(entity));
        app.step_fixed(step).unwrap();
        assert!(app.world().get::<Disabled>(target).is_some());
    }

    #[derive(Component)]
    struct Registered(f32);

    #[derive(Resource)]
    struct RejectWrite(bool);

    #[derive(Component, Schema)]
    #[schema(crate = "nara_reflect", id = "test.TimelineSchema", version = 1)]
    struct Reflected {
        value: f32,
    }

    fn property(
        target: TimelineTarget,
        component_type: &str,
        field_path: &str,
        keyframes: Vec<TimelineKeyframe>,
    ) -> TimelineTrack {
        TimelineTrack::Property {
            target,
            component_type: component_type.into(),
            field_path: field_path.into(),
            keyframes,
        }
    }

    fn key(time_secs: f32, value: f32, interpolation: TimelineInterpolation) -> TimelineKeyframe {
        TimelineKeyframe {
            time_secs,
            value: KeyframeValue::F32(value),
            interpolation,
        }
    }

    fn actor_activation(intervals: Vec<ActivationInterval>) -> TimelineTrack {
        TimelineTrack::Activation {
            target: TimelineTarget::Named("actor".into()),
            intervals,
            restore_on_stop: true,
        }
    }

    fn actor_binding(actor: Entity) -> TimelineBindings {
        TimelineBindings {
            named: [("actor".into(), actor)].into(),
            ..Default::default()
        }
    }

    fn depth(target: TimelineTarget, value: f32) -> TimelineTrack {
        property(
            target,
            "nara.RenderOrder2d",
            "sub_order",
            vec![key(0.0, value, TimelineInterpolation::Step)],
        )
    }

    #[test]
    fn repeated_large_messages_exceed_the_byte_budget_before_property_commit() {
        let mut app = app();
        let payload = "x".repeat(16 * 1024);
        let handle = add(
            &mut app,
            1.0,
            vec![
                depth(TimelineTarget::SelfEntity, 7.0),
                TimelineTrack::Signal {
                    name: "markers".into(),
                    markers: vec![SignalMarker {
                        time_secs: 0.5,
                        name: "large".into(),
                        payload: Some(payload.clone()),
                    }],
                },
            ],
        );
        let mut player = fixed(handle);
        player.loop_mode = TimelineLoopMode::Loop;
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((player, RenderOrder2d::default()))
            .id();
        app.step_fixed(Duration::from_secs(2048)).unwrap();
        assert!(matches!(
            read(&app, entity).error(),
            Some(TimelinePlaybackError::MessageByteLimit)
        ));
        assert_eq!(read(&app, entity).position_secs(), 0.0);
        assert_eq!(
            app.world().get::<RenderOrder2d>(entity).unwrap().sub_order,
            0.0
        );
        assert!(messages::<TimelineSignalEvent>(&mut app).is_empty());
        app.step_fixed(Duration::from_millis(500)).unwrap();
        assert!(read(&app, entity).error().is_none());
        assert_eq!(
            app.world().get::<RenderOrder2d>(entity).unwrap().sub_order,
            7.0
        );
        assert_eq!(
            messages::<TimelineSignalEvent>(&mut app)[0]
                .marker
                .payload
                .as_deref(),
            Some(payload.as_str())
        );
    }

    #[test]
    fn fixed_message_budget_and_samples_match_across_display_frame_grouping() {
        #[derive(Debug, PartialEq)]
        struct Sample {
            tick: u64,
            position: f64,
            depth: f32,
            error: Option<String>,
            events: Vec<(String, usize)>,
        }

        #[derive(Default, Resource)]
        struct Samples(Vec<Sample>);

        let run = |batched| {
            let mut app = app();
            app.init_resource::<Samples>().unwrap();
            let handle = add(
                &mut app,
                1.0,
                vec![
                    property(
                        TimelineTarget::SelfEntity,
                        "nara.RenderOrder2d",
                        "sub_order",
                        vec![
                            key(0.0, 0.0, TimelineInterpolation::Linear),
                            key(1.0, 8.0, TimelineInterpolation::Linear),
                        ],
                    ),
                    TimelineTrack::Signal {
                        name: "markers".into(),
                        markers: vec![SignalMarker {
                            time_secs: 0.5,
                            name: "large".into(),
                            payload: Some("x".repeat(16 * 1024)),
                        }],
                    },
                ],
            );
            let mut player = fixed(handle);
            player.loop_mode = TimelineLoopMode::Loop;
            let entity = app
                .world_mut()
                .unwrap()
                .spawn((player, RenderOrder2d::default()))
                .id();
            app.add_systems(
                CoreStage::FixedUpdate,
                (move |time: Res<FixedTime>,
                       poses: Query<(&TimelinePlayer, &RenderOrder2d)>,
                       mut events: MessageReader<FixedMessage<TimelineSignalEvent>>,
                       mut samples: ResMut<Samples>| {
                    let (player, pose) = poses.get(entity).unwrap();
                    samples.0.push(Sample {
                        tick: time.tick(),
                        position: player.position_secs(),
                        depth: pose.sub_order,
                        error: player.error().map(ToString::to_string),
                        events: events
                            .read()
                            .map(|event| {
                                let marker = &event.0.marker;
                                (marker.name.clone(), marker.payload.as_ref().unwrap().len())
                            })
                            .collect(),
                    });
                })
                .in_set(FixedUpdateSet::Finalize),
            )
            .unwrap();
            app.update_with_delta(Duration::ZERO).unwrap();
            assert!(app.world().resource::<Samples>().0.is_empty());
            let step = Duration::from_millis(600_125);
            if batched {
                app.step_fixed_batch(step, NonZeroU32::new(2).unwrap())
                    .unwrap();
            } else {
                app.step_fixed(step).unwrap();
                app.update_with_delta(Duration::ZERO).unwrap();
                app.step_fixed(step).unwrap();
            }
            app.world_mut()
                .unwrap()
                .remove_resource::<Samples>()
                .unwrap()
                .0
        };
        let samples = run(false);
        assert_eq!(samples, run(true));
        assert_eq!(samples.len(), 2);
        for (index, sample) in samples.iter().enumerate() {
            assert_eq!(sample.tick, index as u64 + 1);
            assert_eq!(sample.position, 0.125 * sample.tick as f64);
            assert_eq!(sample.depth, sample.tick as f32);
            assert!(sample.error.is_none());
            assert_eq!(sample.events.len(), 600);
            assert!(
                sample
                    .events
                    .iter()
                    .all(|(name, bytes)| name == "large" && *bytes == 16 * 1024)
            );
        }
    }

    #[derive(Clone, Copy)]
    enum Invalidation {
        Stop,
        Seek,
        Despawn,
        ChangeSpeed,
    }

    #[derive(Resource)]
    struct InvalidateDuringCommit(InvalidatePlayer);

    #[derive(Clone, Copy, Component)]
    #[component(on_insert = invalidate_player)]
    struct InvalidatePlayer {
        owner: Entity,
        action: Invalidation,
    }

    fn invalidate_player(mut world: DeferredWorld, context: HookContext) {
        let InvalidatePlayer { owner, action } =
            *world.get::<InvalidatePlayer>(context.entity).unwrap();
        if matches!(action, Invalidation::Despawn) {
            world.commands().entity(owner).despawn();
        } else if let Some(mut player) = world.get_mut::<TimelinePlayer>(owner) {
            match action {
                Invalidation::Stop => player.stop(),
                Invalidation::Seek => player.seek(0.8, true),
                Invalidation::ChangeSpeed => player.speed = 2.0,
                Invalidation::Despawn => unreachable!(),
            }
        }
    }

    #[test]
    fn invalidating_the_real_player_in_a_property_hook_rolls_back_the_pose() {
        for action in [
            Invalidation::Stop,
            Invalidation::Seek,
            Invalidation::Despawn,
            Invalidation::ChangeSpeed,
        ] {
            let mut app = app();
            app.world_mut()
                .unwrap()
                .resource_mut::<PropertyAppliers>()
                .register_prepared(
                    "test.InvalidatingTimelineWriter",
                    |world, entity, _, value| {
                        let KeyframeValue::F32(value) = *value else {
                            return Ok(PreparedPropertyWrite::Unhandled);
                        };
                        let before = world.get::<Registered>(entity).unwrap().0;
                        let invalidation = world.resource::<InvalidateDuringCommit>().0;
                        Ok(PreparedPropertyWrite::reversible(
                            move |world| {
                                world.get_mut::<Registered>(entity).unwrap().0 = value;
                                world.entity_mut(entity).insert(invalidation);
                                true
                            },
                            move |world| {
                                world.get_mut::<Registered>(entity).unwrap().0 = before;
                                world.entity_mut(entity).remove::<InvalidatePlayer>();
                            },
                        ))
                    },
                    |_, _, _| Ok(true),
                );
            let actor = TimelineTarget::Named("actor".into());
            let handle = add(
                &mut app,
                1.0,
                vec![
                    depth(actor.clone(), 7.0),
                    property(
                        actor,
                        "test.InvalidatingTimelineWriter",
                        "value",
                        vec![key(0.0, 9.0, TimelineInterpolation::Step)],
                    ),
                    actor_activation(vec![]),
                    signals(&[(0.25, "skipped")]),
                ],
            );
            let world = app.world_mut().unwrap();
            let actor = world
                .spawn((Registered(5.0), RenderOrder2d::default()))
                .id();
            let owner = world.spawn((fixed(handle), actor_binding(actor))).id();
            world.insert_resource(InvalidateDuringCommit(InvalidatePlayer { owner, action }));
            app.step_fixed(Duration::from_millis(500)).unwrap();
            match action {
                Invalidation::Despawn => assert!(app.world().get_entity(owner).is_err()),
                Invalidation::Stop => {
                    assert_eq!(read(&app, owner).state, TimelinePlaybackState::Stopped)
                }
                Invalidation::ChangeSpeed => assert_eq!(read(&app, owner).speed, 2.0),
                Invalidation::Seek => assert_eq!(read(&app, owner).position_secs(), 0.0),
            }
            assert_eq!(app.world().get::<Registered>(actor).unwrap().0, 5.0);
            assert_eq!(
                app.world().get::<RenderOrder2d>(actor).unwrap().sub_order,
                0.0
            );
            assert!(app.world().get::<Disabled>(actor).is_none());
            assert!(messages::<TimelineSignalEvent>(&mut app).is_empty());
            assert!(messages::<TimelineActivationEvent>(&mut app).is_empty());
        }
    }

    #[test]
    fn unresident_assets_release_activation_and_pose_for_playing_and_paused_players() {
        for (switch, pause) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut app = app();
            let handle = add(
                &mut app,
                1.0,
                vec![
                    depth(TimelineTarget::SelfEntity, 3.0),
                    actor_activation(vec![]),
                ],
            );
            let world = app.world_mut().unwrap();
            let actor = world.spawn_empty().id();
            let owner = world
                .spawn((
                    fixed(handle),
                    actor_binding(actor),
                    RenderOrder2d::default(),
                ))
                .id();
            let step = Duration::from_millis(250);
            app.step_fixed(step).unwrap();
            assert!(app.world().get::<Disabled>(actor).is_some());
            assert_eq!(
                app.world()
                    .resource::<Assets<PropertyAnimationClip>>()
                    .len(),
                0
            );
            let world = app.world_mut().unwrap();
            if pause {
                world.get_mut::<TimelinePlayer>(owner).unwrap().pause();
            }
            let (awaited, asset) = if switch {
                let missing = allocate_anonymous_handle().unwrap();
                world
                    .get_mut::<TimelinePlayer>(owner)
                    .unwrap()
                    .play(missing);
                (
                    missing,
                    world
                        .resource::<Assets<TimelineAsset>>()
                        .get(handle)
                        .unwrap()
                        .clone(),
                )
            } else {
                (
                    handle,
                    world
                        .resource_mut::<Assets<TimelineAsset>>()
                        .remove(handle)
                        .unwrap(),
                )
            };
            app.step_fixed(step).unwrap();
            assert!(app.world().get::<Disabled>(actor).is_none());
            assert!(
                app.world()
                    .resource::<Assets<PropertyAnimationClip>>()
                    .is_empty()
            );
            assert_eq!(
                read(&app, owner).position_secs(),
                if switch { 0.0 } else { 0.25 }
            );
            app.world_mut()
                .unwrap()
                .resource_mut::<Assets<TimelineAsset>>()
                .insert(awaited, asset);
            app.step_fixed(step).unwrap();
            assert!(app.world().get::<Disabled>(actor).is_some());
            assert_eq!(
                app.world()
                    .resource::<Assets<PropertyAnimationClip>>()
                    .len(),
                0
            );
        }
    }

    #[test]
    fn replacing_a_self_disable_externally_suspends_playback_and_releases_targets() {
        let mut app = app();
        let handle = add(
            &mut app,
            1.0,
            vec![
                TimelineTrack::Activation {
                    target: TimelineTarget::SelfEntity,
                    intervals: vec![ActivationInterval {
                        start_secs: 0.75,
                        end_secs: 1.0,
                    }],
                    restore_on_stop: true,
                },
                actor_activation(vec![]),
            ],
        );
        let world = app.world_mut().unwrap();
        let actor = world.spawn_empty().id();
        let owner = world.spawn((fixed(handle), actor_binding(actor))).id();
        let step = Duration::from_millis(250);
        app.step_fixed(step).unwrap();
        assert!(app.world().get::<Disabled>(owner).is_some());
        assert!(app.world().get::<Disabled>(actor).is_some());
        app.world_mut().unwrap().entity_mut(owner).insert(Disabled);
        for _ in 0..2 {
            app.step_fixed(step).unwrap();
            assert_eq!(read(&app, owner).position_secs(), 0.25);
            assert!(app.world().get::<Disabled>(owner).is_some());
            assert!(app.world().get::<Disabled>(actor).is_none());
        }
        app.world_mut()
            .unwrap()
            .entity_mut(owner)
            .remove::<Disabled>();
        app.step_fixed(step).unwrap();
        assert_eq!(read(&app, owner).position_secs(), 0.5);
        assert!(app.world().get::<Disabled>(owner).is_some());
        assert!(app.world().get::<Disabled>(actor).is_some());
        app.step_fixed(step).unwrap();
        assert_eq!(read(&app, owner).position_secs(), 0.75);
        assert!(app.world().get::<Disabled>(owner).is_none());
    }

    #[test]
    fn another_timeline_disabling_a_player_suspends_it_until_the_claim_is_released() {
        let mut app = app();
        let handle = add(&mut app, 4.0, vec![actor_activation(vec![])]);
        let world = app.world_mut().unwrap();
        let actor = world.spawn_empty().id();
        let owner = world.spawn((fixed(handle), actor_binding(actor))).id();
        let step = Duration::from_millis(250);
        app.step_fixed(step).unwrap();
        assert!(app.world().get::<Disabled>(actor).is_some());
        let controller = app
            .world_mut()
            .unwrap()
            .spawn((fixed(handle), actor_binding(owner)))
            .id();
        app.step_fixed(step).unwrap();
        assert!(app.world().get::<Disabled>(owner).is_some());
        assert!(app.world().get::<Disabled>(actor).is_none());
        let paused_position = read(&app, owner).position_secs();
        app.step_fixed(step).unwrap();
        assert_eq!(read(&app, owner).position_secs(), paused_position);
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(controller)
            .unwrap()
            .stop();
        app.step_fixed(step).unwrap();
        assert!(app.world().get::<Disabled>(owner).is_none());
        assert!(app.world().get::<Disabled>(actor).is_some());
        assert_eq!(read(&app, owner).position_secs(), paused_position + 0.25);
    }

    #[test]
    fn hermite_zero_norm_matches_the_property_track_limiting_rotation() {
        use nara_animation::{Easing, PropertyKeyframe, PropertyTrack};
        use nara_core::{Quat, Vec4};
        use nara_scene::spatial::Transform;

        let mut app = app();
        let value = KeyframeValue::Quat(Quat::IDENTITY);
        let incoming = KeyframeValue::Vec4(Vec4::new(2.0, 0.0, 0.0, 4.0));
        let outgoing = KeyframeValue::Vec4(Vec4::new(2.0, 0.0, 0.0, -4.0));
        let keys = [0.0, 1.0].map(|time_secs| TimelineKeyframe {
            time_secs,
            value: value.clone(),
            interpolation: TimelineInterpolation::Hermite(Box::new(PropertyTangents {
                incoming: incoming.clone(),
                outgoing: outgoing.clone(),
            })),
        });
        let track = PropertyTrack::new(
            None,
            nara_reflect::ComponentTypeId::new(Transform::COMPONENT_ID),
            "rotation".parse().unwrap(),
            keys.iter()
                .map(|key| {
                    PropertyKeyframe::new(
                        Duration::from_secs_f32(key.time_secs),
                        value.clone(),
                        Easing::Linear,
                    )
                    .with_tangents(incoming.clone(), outgoing.clone())
                })
                .collect(),
        )
        .unwrap();
        let handle = add(
            &mut app,
            1.0,
            vec![property(
                TimelineTarget::SelfEntity,
                Transform::COMPONENT_ID,
                "rotation",
                keys.into(),
            )],
        );
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((fixed(handle), Transform::default()))
            .id();
        let midpoint = Duration::from_millis(500);
        app.step_fixed(midpoint).unwrap();
        let KeyframeValue::Quat(expected) = track.sample(midpoint).into_owned() else {
            panic!("expected rotation")
        };
        assert_eq!(expected.x.abs(), 1.0);
        assert_eq!(
            app.world().get::<Transform>(entity).unwrap().rotation,
            expected
        );
    }

    #[test]
    fn one_property_transaction_uses_registered_and_schema_writers_and_releases_pose_driver() {
        let mut app = App::new();
        app.add_plugins((
            ComponentRegistryPlugin,
            AssetPlugin,
            ScenePlugin,
            AnimationPlugin,
            TimelinePlugin,
            SpatialPlugin,
        ))
        .unwrap();
        app.register_scene_component::<Reflected>().unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(RejectWrite(true));
        world.resource_mut::<PropertyAppliers>().register_prepared(
            "test.TimelineWriter",
            |world, entity, _, value| {
                let KeyframeValue::F32(value) = *value else {
                    return Ok(PreparedPropertyWrite::Unhandled);
                };
                let old = world.get::<Registered>(entity).unwrap().0;
                Ok(PreparedPropertyWrite::reversible(
                    move |world| {
                        world.get_mut::<Registered>(entity).unwrap().0 = value;
                        !world.resource::<RejectWrite>().0
                    },
                    move |world| world.get_mut::<Registered>(entity).unwrap().0 = old,
                ))
            },
            |_, _, _| Ok(true),
        );
        let tangent = |incoming, outgoing| {
            TimelineInterpolation::Hermite(Box::new(PropertyTangents {
                incoming: KeyframeValue::F32(incoming),
                outgoing: KeyframeValue::F32(outgoing),
            }))
        };
        let handle = add(
            &mut app,
            1.0,
            vec![
                signals(&[(0.0, "start"), (0.5, "sampled")]),
                property(
                    TimelineTarget::SelfEntity,
                    "nara.RenderOrder2d",
                    "sub_order",
                    vec![
                        key(0.0, 0.0, tangent(100.0, 4.0)),
                        key(1.0, 1.0, tangent(2.0, 0.0)),
                    ],
                ),
                property(
                    TimelineTarget::SelfEntity,
                    "test.TimelineWriter",
                    "value",
                    vec![key(0.0, 11.0, TimelineInterpolation::Step)],
                ),
                property(
                    TimelineTarget::Named("actor".into()),
                    Reflected::COMPONENT_ID,
                    "value",
                    vec![key(0.0, 13.0, TimelineInterpolation::Step)],
                ),
            ],
        );
        let world = app.world_mut().unwrap();
        let target = world.spawn((Reflected { value: 3.0 }, Disabled)).id();
        let entity = world
            .spawn((
                fixed(handle),
                RenderOrder2d::default(),
                Registered(5.0),
                TimelineBindings {
                    named: [("actor".into(), target)].into(),
                    ..TimelineBindings::default()
                },
            ))
            .id();
        let step = Duration::from_millis(500);
        app.step_fixed(step).unwrap();
        assert!(matches!(
            read(&app, entity).error(),
            Some(TimelinePlaybackError::PoseRejected)
        ));
        assert_eq!(read(&app, entity).position_secs(), 0.0);
        assert!(signal_names(&mut app).is_empty());
        assert_eq!(app.world().get::<Registered>(entity).unwrap().0, 5.0);
        assert_eq!(
            app.world().get::<RenderOrder2d>(entity).unwrap().sub_order,
            0.0
        );
        assert_eq!(app.world().get::<Reflected>(target).unwrap().value, 3.0);
        app.world_mut().unwrap().resource_mut::<RejectWrite>().0 = false;
        app.step_fixed(step).unwrap();
        assert!(read(&app, entity).error().is_none());
        assert_eq!(signal_names(&mut app), ["start", "sampled"]);
        assert_eq!(app.world().get::<Registered>(entity).unwrap().0, 11.0);
        assert_eq!(app.world().get::<Reflected>(target).unwrap().value, 13.0);
        assert_eq!(
            app.world()
                .get::<GlobalRenderOrder2d>(entity)
                .unwrap()
                .sub_order,
            0.75
        );
        assert!(messages::<PropertyAnimationEvent>(&mut app).is_empty());
        assert_eq!(
            app.world()
                .resource::<Assets<PropertyAnimationClip>>()
                .len(),
            0
        );

        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(entity)
            .unwrap()
            .stop();
        app.step_fixed(step).unwrap();
        assert!(
            app.world()
                .resource::<Assets<PropertyAnimationClip>>()
                .is_empty()
        );
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(entity)
            .unwrap()
            .restart();
        app.step_fixed(step).unwrap();
        assert_eq!(
            app.world()
                .resource::<Assets<PropertyAnimationClip>>()
                .len(),
            0
        );
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<TimelinePlayer>();
        app.step_fixed(step).unwrap();
        assert!(
            app.world()
                .resource::<Assets<PropertyAnimationClip>>()
                .is_empty()
        );
    }

    #[test]
    fn cooked_loader_registers_typed_audio_edges_and_player_resolves_cues() {
        use nara_asset::{
            AssetAppExt, AssetDependencyKind, AssetProductRef, AssetServer, NpakEntryKind,
            RuntimeAssetMode, RuntimeAssetSource, load_asset_sync,
            source::{MemoryAssetSource, asset_id_path},
        };
        let id = "05c311a8-cf97-48d8-a56e-70bcab64ec5b".parse().unwrap();
        let clip = CLIP.parse().unwrap();
        let asset = TimelineAsset::new(
            0.0,
            vec![
                TimelineTrack::AudioCue {
                    markers: vec![AudioCueMarker {
                        time_secs: 0.0,
                        clip,
                        bus: "music".into(),
                        volume: 1.0,
                        pitch: 1.0,
                        target: TimelineTarget::SelfEntity,
                    }],
                },
                TimelineTrack::CameraCut {
                    markers: vec![CameraCutMarker {
                        time_secs: 0.0,
                        camera: TimelineTarget::Named("camera".into()),
                        blend_secs: 0.1,
                    }],
                },
            ],
        )
        .unwrap();
        let mut files = MemoryAssetSource::new();
        files
            .insert(&asset_id_path(id), asset.encode_cooked().unwrap())
            .unwrap();
        let mut app = app();
        app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            files,
            [(id, NpakEntryKind::Timeline)],
        ))
        .unwrap();
        let world = app.world_mut().unwrap();
        let handle = load_asset_sync::<TimelineAsset>(world, id).unwrap();
        let edges = world
            .resource::<AssetServer>()
            .dependency_graph()
            .dependencies_of(AssetProductRef::primary(id));
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].target, AssetProductRef::primary(clip));
        assert_eq!(edges[0].expected_kind, Some(NpakEntryKind::Audio));
        assert_eq!(edges[0].kind, AssetDependencyKind::Weak);
        let camera = world.spawn_empty().id();
        let entity = world
            .spawn((
                fixed(handle),
                TimelineBindings {
                    named: [("camera".into(), camera)].into(),
                    ..TimelineBindings::default()
                },
            ))
            .id();
        app.step_fixed(Duration::from_millis(1)).unwrap();
        assert_eq!(
            messages::<TimelineAudioCueEvent>(&mut app)[0].target,
            Some(entity)
        );
        assert_eq!(
            messages::<TimelineCameraCutEvent>(&mut app)[0].camera,
            Some(camera)
        );
        assert_eq!(messages::<TimelineFinished>(&mut app).len(), 1);
        app.step_fixed(Duration::from_millis(1)).unwrap();
        assert!(messages::<TimelineAudioCueEvent>(&mut app).is_empty());
    }

    #[test]
    fn fixed_authored_60hz_boundaries_are_exact() {
        let mut app = app();
        let step = FixedTime::DEFAULT_TIMESTEP;
        let ticks = (0..=60)
            .map(|i| (i as f32 / 60., "beat"))
            .collect::<Vec<_>>();
        let handle = add(
            &mut app,
            1.,
            vec![
                signals(&ticks),
                property(
                    TimelineTarget::SelfEntity,
                    "nara.RenderOrder2d",
                    "sub_order",
                    vec![
                        key(0., 0., TimelineInterpolation::Step),
                        key(0.3, 7., TimelineInterpolation::Step),
                    ],
                ),
                actor_activation(vec![ActivationInterval {
                    start_secs: 0.3,
                    end_secs: 0.7,
                }]),
            ],
        );
        let w = app.world_mut().unwrap();
        let target = w.spawn(Disabled).id();
        let entity = w
            .spawn((
                fixed(handle),
                RenderOrder2d::default(),
                actor_binding(target),
            ))
            .id();
        for tick in 1..=60 {
            app.step_fixed(step).unwrap();
            let events = messages::<TimelineSignalEvent>(&mut app);
            assert_eq!(events.len(), if tick == 1 { 2 } else { 1 });
            assert_eq!(events.last().unwrap().marker.time_secs, tick as f32 / 60.);
            let c = read(&app, entity).fixed_cursor().unwrap();
            assert_eq!(c.nanos, tick * 16_666_667);
            assert_eq!(
                app.world().get::<Disabled>(target).is_none(),
                (18..42).contains(&tick)
            );
            assert_eq!(
                app.world().get::<RenderOrder2d>(entity).unwrap().sub_order,
                if tick < 18 { 0. } else { 7. }
            );
        }
        assert_eq!(messages::<TimelineFinished>(&mut app).len(), 1);
    }

    #[test]
    fn changing_elapsed_step_never_moves_authored_markers() {
        for (first, second, at_first) in [(100, 60, true), (60, 100, false)] {
            let mut app = app();
            let h = add(&mut app, 1., vec![signals(&[(0.1, "hit")])]);
            let e = app.world_mut().unwrap().spawn(fixed(h)).id();
            for (ms, hit) in [(first, at_first), (second, !at_first), (first, false)] {
                app.step_fixed(Duration::from_millis(ms)).unwrap();
                assert!(read(&app, e).error().is_none());
                assert_eq!(
                    signal_names(&mut app),
                    if hit { vec!["hit"] } else { vec![] }
                );
            }
        }
    }

    #[test]
    fn fixed_fraction_cancels_across_rate_changes_and_reflects_with_the_cursor() {
        let mut app = app();
        let h = add(&mut app, 1., vec![]);
        let e = app.world_mut().unwrap().spawn(fixed(h)).id();
        let advance = |app: &mut App, n, d| {
            app.world_mut()
                .unwrap()
                .get_mut::<TimelinePlayer>(e)
                .unwrap()
                .set_fixed_rate(n, NonZeroU32::new(d).unwrap());
            app.step_fixed_simulation(Duration::from_nanos(1)).unwrap();
            read(app, e).fixed_cursor().unwrap()
        };
        advance(&mut app, 10, 1);
        for (n, d) in [(1, 2), (-1, 2), (1, 3), (-1, 3)] {
            advance(&mut app, n, d);
            let c = advance(&mut app, -n, d);
            assert_eq!((c.nanos, c.remainder), (10, 0));
        }
        advance(&mut app, 1, 2);
        let c = advance(&mut app, 1, 3);
        assert_eq!((c.nanos, c.remainder, c.denominator), (10, 5, 6));
        let c = advance(&mut app, 1, 6);
        assert_eq!((c.nanos, c.remainder), (11, 0));
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(e)
            .unwrap()
            .loop_mode = TimelineLoopMode::PingPong;
        let c = advance(&mut app, -23, 2);
        assert_eq!(
            (c.nanos, c.remainder, c.remainder_negative, c.forward),
            (0, 1, false, true)
        );
        let c = advance(&mut app, -1, 2);
        assert_eq!((c.nanos, c.remainder), (1, 0));
    }

    fn strict(tracks: Vec<TimelineTrack>) -> (App, Entity, Entity) {
        let h = allocate_anonymous_handle().unwrap();
        let mut app = App::new();
        app.add_plugin(StrictTimelinePlugin::new([(
            h,
            TimelineAsset::new(1., tracks).unwrap(),
        )]))
        .unwrap();
        let w = app.world_mut().unwrap();
        let actor = w.spawn_empty().id();
        let owner = w
            .spawn((
                TimelinePlayer::new_fixed(h, 1),
                actor_binding(actor),
                nara_scene::EntityIdentity("87ff874b-ee5c-4757-929b-fd069e1c62bf".parse().unwrap()),
            ))
            .id();
        (app, owner, actor)
    }

    #[test]
    fn strict_rejects_frame_players_and_releases_claims_on_clock_change() {
        let (mut app, owner, actor) = strict(vec![actor_activation(vec![ActivationInterval {
            start_secs: 0.5,
            end_secs: 1.,
        }])]);
        let h = read(&app, owner).timeline;
        let frame = app.world_mut().unwrap().spawn(TimelinePlayer::new(h)).id();
        app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        assert!(matches!(
            read(&app, frame).error(),
            Some(TimelinePlaybackError::NonFixedClock)
        ));
        assert_eq!(timeline_activation_owner(app.world(), actor), Some(owner));
        assert!(app.world().get::<Disabled>(actor).is_some());
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(owner)
            .unwrap()
            .clock = SimClock::Real;
        app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        assert!(matches!(
            read(&app, owner).error(),
            Some(TimelinePlaybackError::NonFixedClock)
        ));
        assert_eq!(timeline_activation_owner(app.world(), actor), None);
        assert!(app.world().get::<Disabled>(actor).is_none());
    }

    #[test]
    fn strict_rejects_uncovered_writes_before_a_predictive_branch_can_leak() {
        use nara_scene::spatial::{Transform, Visibility};
        let actor_target = TimelineTarget::Named("actor".into());
        let transform = property(
            actor_target.clone(),
            "nara.Transform",
            "translation.x",
            vec![key(0., 12., TimelineInterpolation::Step)],
        );
        let visibility = property(
            actor_target,
            Visibility::COMPONENT_ID,
            "mode",
            vec![TimelineKeyframe {
                value: KeyframeValue::String("hidden".into()),
                ..key(0., 0., TimelineInterpolation::Step)
            }],
        );
        let (mut app, owner, actor) = strict(vec![transform.clone(), visibility]);
        app.world_mut()
            .unwrap()
            .entity_mut(actor)
            .insert((Visibility::Visible, Transform::IDENTITY));
        let before = app.capture_fixed_timeline().unwrap();
        app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        assert!(matches!(
            read(&app, owner).error(),
            Some(TimelinePlaybackError::UncoveredProperty { track: 1 })
        ));
        assert_eq!(
            app.world().get::<Transform>(actor),
            Some(&Transform::IDENTITY)
        );
        app.restore_fixed_timeline(&before).unwrap();
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(owner)
            .unwrap()
            .pause();
        app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        assert_eq!(
            app.world().get::<Visibility>(actor),
            Some(&Visibility::Visible)
        );

        let (mut app, owner, actor) = strict(vec![transform]);
        app.world_mut()
            .unwrap()
            .entity_mut(actor)
            .insert(Transform::IDENTITY);
        app.world_mut()
            .unwrap()
            .resource_mut::<PropertyAppliers>()
            .register_prepared(
                "nara.Transform",
                |_, _, _, _| panic!("uncovered override ran"),
                |_, _, _| Ok(true),
            );
        app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        assert!(matches!(
            read(&app, owner).error(),
            Some(TimelinePlaybackError::UncoveredProperty { track: 0 })
        ));
    }

    #[test]
    fn strict_initial_activation_uses_quantized_keys_at_both_ends() {
        for reverse in [false, true] {
            let (mut app, owner, actor) =
                strict(vec![actor_activation(vec![ActivationInterval {
                    start_secs: 0.0000000004,
                    end_secs: 1.,
                }])]);
            if reverse {
                app.world_mut()
                    .unwrap()
                    .get_mut::<TimelinePlayer>(owner)
                    .unwrap()
                    .speed = -1.;
            } else {
                app.world_mut().unwrap().entity_mut(actor).insert(Disabled);
            }
            app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
                .unwrap();
            let events = app.world().resource::<TimelineOutputs>().events();
            let (id, TimelineOutput::Activation(event)) = &events[0] else {
                panic!("expected initial activation")
            };
            assert_eq!(id.marker_index, u32::MAX);
            assert_eq!(event.active, !reverse);
            assert_eq!(event.time_secs, if reverse { 1.00000002 } else { 0. });
            assert_eq!(events.len(), if reverse { 2 } else { 1 });
            assert!(app.world().get::<Disabled>(actor).is_none());
        }
    }

    #[test]
    fn unresolved_cut_name_remains_in_the_digest_after_player_removal() {
        let digest = |name: &str| {
            let (mut app, owner, _) = strict(vec![TimelineTrack::CameraCut {
                markers: vec![CameraCutMarker {
                    time_secs: 0.,
                    camera: TimelineTarget::Named(name.into()),
                    blend_secs: 0.,
                }],
            }]);
            app.step_fixed_simulation(FixedTime::DEFAULT_TIMESTEP)
                .unwrap();
            assert!(matches!(
                app.world().resource::<TimelineOutputs>().events(),
                [(
                    _,
                    TimelineOutput::CameraCut(TimelineCameraCutEvent { camera: None, .. })
                )]
            ));
            app.world_mut()
                .unwrap()
                .entity_mut(owner)
                .remove::<TimelinePlayer>();
            let mut out = nara_app::FixedBytes::new(&|_| None);
            app.encode_fixed_checkpoints(&[], &mut out);
            out.try_finish().unwrap()
        };
        assert_ne!(digest("a"), digest("b"));
    }

    #[test]
    fn fixed_fractional_rate_preserves_remainder() {
        let mut app = app();
        let handle = add(&mut app, 1000., vec![]);
        let players = [(1, 3), (2, 3), (3, 2), (-1, 3), (-2, 3), (-3, 2)].map(|(n, d)| {
            let mut p = fixed(handle);
            if n > 0 {
                p.set_fixed_rate(n, NonZeroU32::new(d).unwrap());
            } else {
                p.speed = n as f32 / d as f32;
            }
            (app.world_mut().unwrap().spawn(p).id(), n, d)
        });
        let step = FixedTime::DEFAULT_TIMESTEP;
        let check = |app: &App, tick: u64| {
            for (e, n, d) in players {
                let c = read(app, e).fixed_cursor().unwrap();
                let scaled = 16_666_667 * tick * u64::from(n.unsigned_abs());
                let offset = scaled / u64::from(d);
                let start = 60_000 * 16_666_667;
                assert_eq!(c.nanos, if n < 0 { start - offset } else { offset });
                assert_eq!(
                    (c.remainder, c.denominator, c.forward),
                    ((scaled % u64::from(d)) as u32, d, n > 0)
                );
            }
        };
        app.step_fixed_simulation(step).unwrap();
        check(&app, 1);
        let snapshot = app.capture_fixed_timeline().unwrap();
        for last in [1001, 17] {
            app.restore_fixed_timeline(&snapshot).unwrap();
            for tick in 2..=last {
                app.step_fixed_simulation(step).unwrap();
                check(&app, tick);
            }
        }
    }

    #[test]
    fn fixed_loop_and_pingpong_crossings_match_oracle() {
        for mode in [TimelineLoopMode::Loop, TimelineLoopMode::PingPong] {
            for rate in [-11, 11] {
                let mut app = app();
                let names = ["a", "b", "c", "d", "e"];
                let handle = add(
                    &mut app,
                    1.,
                    vec![signals(&[
                        (0., "a"),
                        (0.25, "b"),
                        (0.5, "c"),
                        (0.75, "d"),
                        (1., "e"),
                    ])],
                );
                let mut player = fixed(handle);
                player.speed = rate as f32;
                player.loop_mode = mode;
                let entity = app.world_mut().unwrap().spawn(player).id();
                let mut forward = rate > 0;
                let mut pos = if forward { 0usize } else { 4 };
                let mut repeats = 0;
                let mut expected = vec![names[pos]];
                for _ in 0..9 {
                    // Walk one quarter-second at a time, independently of the segment algorithm.
                    for _ in 0..11 {
                        if forward {
                            pos += 1;
                        } else {
                            pos -= 1;
                        }
                        expected.push(names[pos]);
                        if pos == 0 || pos == 4 {
                            repeats += 1;
                            if mode == TimelineLoopMode::Loop {
                                pos = 4 - pos;
                                expected.push(names[pos]);
                            } else {
                                forward = !forward;
                            }
                        }
                    }
                    app.step_fixed(Duration::from_millis(250)).unwrap();
                    assert_eq!(signal_names(&mut app), expected);
                    expected.clear();
                    let c = read(&app, entity).fixed_cursor().unwrap();
                    assert_eq!(
                        (c.nanos, c.forward, c.repeats),
                        (pos as u64 * 250_000_000, forward, repeats)
                    );
                }
            }
        }
    }
    #[test]
    fn fixed_seek_is_explicit_and_replayable() {
        let mut app = App::new();
        let handle = allocate_anonymous_handle().unwrap();
        let asset = TimelineAsset::new(
            1.,
            vec![
                signals(&[(0., "zero"), (0.25, "a"), (0.75, "b"), (1., "end")]),
                actor_activation(vec![ActivationInterval {
                    start_secs: 0.25,
                    end_secs: 0.75,
                }]),
            ],
        )
        .unwrap();
        app.add_plugin(StrictTimelinePlugin::new([(handle, asset)]))
            .unwrap();
        let mut p = fixed(handle);
        p.loop_mode = TimelineLoopMode::Loop;
        p.seek_to(0.5, TimelineSeek::Silent);
        let w = app.world_mut().unwrap();
        let target = w.spawn(Disabled).id();
        let e = w
            .spawn((
                p,
                nara_scene::EntityIdentity("87ff874b-ee5c-4757-929b-fd069e1c62bf".parse().unwrap()),
                actor_binding(target),
            ))
            .id();
        let step = Duration::from_millis(250);
        app.step_fixed_simulation(step).unwrap();
        assert!(
            app.world()
                .resource::<TimelineOutputs>()
                .events()
                .is_empty()
        );
        assert_eq!(timeline_activation_owner(app.world(), target), Some(e));
        assert!(app.world().get::<Disabled>(target).is_none());
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(e)
            .unwrap()
            .seek_to(0., TimelineSeek::Eventful);
        let snapshot = app.capture_fixed_timeline().unwrap();
        let mut first = None;
        for _ in 0..3 {
            app.restore_fixed_timeline(&snapshot).unwrap();
            assert!(
                app.world()
                    .resource::<TimelineOutputs>()
                    .events()
                    .is_empty()
            );
            assert!(app.world().get::<Disabled>(target).is_none());
            app.step_fixed_simulation(step).unwrap();
            assert!(app.world().get::<Disabled>(target).is_some());
            let outputs = app.world().resource::<TimelineOutputs>();
            let names: Vec<_> = outputs
                .events()
                .iter()
                .filter_map(|(_, e)| match e {
                    TimelineOutput::Signal(s) => Some(s.marker.name.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(names, ["a", "zero"]);
            app.world_mut()
                .unwrap()
                .get_mut::<TimelinePlayer>(e)
                .unwrap()
                .speed = 9.;
            app.step_fixed_simulation(step).unwrap();
            let ids: Vec<_> = app
                .world()
                .resource::<TimelineOutputs>()
                .events()
                .iter()
                .map(|(id, _)| *id)
                .collect();
            let zeros: Vec<_> = ids
                .iter()
                .filter(|id| id.track_index == 0 && id.marker_index == 0)
                .map(|id| id.repeat_crossing_ordinal)
                .collect();
            assert_eq!(zeros, [1, 2]);
            assert_eq!(&ids, first.get_or_insert(ids.clone()));
            let committed = app.capture_fixed_timeline().unwrap();
            app.world_mut()
                .unwrap()
                .get_mut::<TimelinePlayer>(e)
                .unwrap()
                .stop();
            app.step_fixed_simulation(step).unwrap();
            assert!(app.world().get::<Disabled>(target).is_some());
            assert_eq!(timeline_activation_owner(app.world(), target), None);
            app.restore_fixed_timeline(&committed).unwrap();
            assert_eq!(timeline_activation_owner(app.world(), target), Some(e));
            assert!(app.world().get::<Disabled>(target).is_none());
            let restored = app.world().resource::<TimelineOutputs>();
            assert!(restored.events().iter().map(|(id, _)| *id).eq(ids));
        }
    }

    #[test]
    fn quantized_collapsed_property_or_interval_is_rejected() {
        let b = 0.3_f32;
        let a = b.next_down();
        for track in [
            property(
                TimelineTarget::SelfEntity,
                "nara.RenderOrder2d",
                "sub_order",
                vec![
                    key(a, 1., TimelineInterpolation::Linear),
                    key(b, 2., TimelineInterpolation::Linear),
                ],
            ),
            actor_activation(vec![ActivationInterval {
                start_secs: a,
                end_secs: b,
            }]),
        ] {
            let mut app = app();
            let handle = add(&mut app, 1., vec![track, signals(&[(0., "start")])]);
            let e = app
                .world_mut()
                .unwrap()
                .spawn((fixed(handle), RenderOrder2d::default()))
                .id();
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            assert!(matches!(
                read(&app, e).error(),
                Some(TimelinePlaybackError::CollapsedTrack { track: 0 })
            ));
            assert!(read(&app, e).fixed_cursor().is_none());
            assert!(signal_names(&mut app).is_empty());
        }
    }

    #[test]
    fn fixed_budget_is_target_independent() {
        // 1024 signals at 16 KiB each including their 128-byte envelope and names.
        // Reserve 96 for initial activation and 64 for completion, then exceed by one.
        for excess in [0, 1] {
            let mut app = app();
            let mut markers = vec![
                SignalMarker {
                    time_secs: 0.,
                    name: "s".into(),
                    payload: Some("x".repeat(16_384 - 128 - 2))
                };
                1024
            ];
            markers[0].payload = Some("x".repeat(16_384 - 128 - 2 - 96 - 64 + excess));
            let handle = add(
                &mut app,
                0.,
                vec![
                    TimelineTrack::Signal {
                        name: "t".into(),
                        markers,
                    },
                    actor_activation(vec![]),
                ],
            );
            let w = app.world_mut().unwrap();
            let actor = w.spawn_empty().id();
            let e = w.spawn((fixed(handle), actor_binding(actor))).id();
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            assert_eq!(
                matches!(
                    read(&app, e).error(),
                    Some(TimelinePlaybackError::MessageByteLimit)
                ),
                excess == 1
            );
            assert_eq!(
                signal_names(&mut app).len(),
                if excess == 0 { 1024 } else { 0 }
            );
            assert_eq!(
                messages::<TimelineActivationEvent>(&mut app).len(),
                1 - excess
            );
            assert_eq!(messages::<TimelineFinished>(&mut app).len(), 1 - excess);
        }
    }

    #[test]
    fn fixed_overflow_is_atomic() {
        let mut app = app();
        let handle = add(
            &mut app,
            1.,
            vec![
                signals(&[(0., "start"), (0.5, "beat")]),
                property(
                    TimelineTarget::SelfEntity,
                    "nara.RenderOrder2d",
                    "sub_order",
                    vec![
                        key(0., 0., TimelineInterpolation::Linear),
                        key(1., 4., TimelineInterpolation::Linear),
                    ],
                ),
                actor_activation(vec![ActivationInterval {
                    start_secs: 0.5,
                    end_secs: 1.,
                }]),
            ],
        );
        let mut player = fixed(handle);
        player.loop_mode = TimelineLoopMode::Loop;
        let w = app.world_mut().unwrap();
        let target = w.spawn_empty().id();
        let e = w
            .spawn((player, actor_binding(target), RenderOrder2d::default()))
            .id();
        let step = Duration::from_millis(250);
        app.step_fixed(step).unwrap();
        let saved = read(&app, e).fixed_cursor().unwrap();
        assert_eq!(signal_names(&mut app), ["start"]);
        assert_eq!(messages::<TimelineActivationEvent>(&mut app).len(), 1);
        for speed in [f32::MAX, 1_000_001.] {
            app.world_mut()
                .unwrap()
                .get_mut::<TimelinePlayer>(e)
                .unwrap()
                .speed = speed;
            app.step_fixed(step).unwrap();
            assert!(matches!(
                read(&app, e).error(),
                Some(
                    TimelinePlaybackError::FixedClockOverflow
                        | TimelinePlaybackError::CrossingLimit
                )
            ));
            assert_eq!(read(&app, e).fixed_cursor(), Some(saved));
            assert_eq!(app.world().get::<RenderOrder2d>(e).unwrap().sub_order, 1.);
            assert_eq!(timeline_activation_owner(app.world(), target), Some(e));
            assert!(app.world().get::<Disabled>(target).is_some());
            assert!(signal_names(&mut app).is_empty());
            assert!(messages::<TimelineActivationEvent>(&mut app).is_empty());
        }
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(e)
            .unwrap()
            .speed = 1.;
        app.step_fixed(step).unwrap();
        assert_eq!(signal_names(&mut app), ["beat"]);
        assert!(app.world().get::<Disabled>(target).is_none());
    }

    #[test]
    fn frame_players_select_real_or_scaled_virtual_time() {
        let mut app = app();
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_time_scale(0.5)
            .unwrap();
        let handle = add(&mut app, 1.0, vec![]);
        let world = app.world_mut().unwrap();
        let virtual_entity = world.spawn(TimelinePlayer::new(handle)).id();
        let mut real = TimelinePlayer::new(handle);
        real.clock = SimClock::Real;
        let real_entity = world.spawn(real).id();
        app.update_with_delta(Duration::from_millis(250)).unwrap();
        assert_eq!(read(&app, virtual_entity).position_secs(), 0.125);
        assert_eq!(read(&app, real_entity).position_secs(), 0.25);
    }
}

#[cfg(feature = "authoring")]
#[test]
fn camera_timeline_preserves_cuts_named_targets_and_hermite_tangents() {
    use nara_animation::{KeyframeValue as Value, PropertyTangents};
    use nara_core::Vec2;
    let target = TimelineTarget::Named("physical".into());
    let cut = TimelineTrack::CameraCut {
        markers: vec![CameraCutMarker {
            time_secs: 0.75,
            camera: target.clone(),
            blend_secs: 0.125,
        }],
    };
    let shake = |component: &str, lift: fn(Vec2) -> Value| TimelineTrack::Property {
        target: target.clone(),
        component_type: component.into(),
        field_path: "max_translation".into(),
        keyframes: vec![TimelineKeyframe {
            time_secs: 0.25,
            value: lift(Vec2::ONE),
            interpolation: TimelineInterpolation::Hermite(Box::new(PropertyTangents {
                incoming: lift(Vec2::X),
                outgoing: lift(Vec2::Y),
            })),
        }],
    };
    let source = TimelineSource {
        version: 1,
        duration: 1.,
        tracks: vec![shake("nara.CameraShake2d", Value::Vec2), cut.clone()],
    };
    use nara_scene_data::authoring::{RawRon, SceneComponent, SceneEntity, UnknownComponent};
    let mut instance = SceneEntity::new(
        nara_core::EntityUuid::try_from_uuid(uuid::Uuid::from_u128(7)).unwrap(),
        "physical",
    );
    let id = nara_reflect::ComponentTypeId::new("nara.CameraShake2d");
    instance.components.insert(
        id.clone(),
        SceneComponent::Unknown(UnknownComponent {
            type_id: id,
            version: nara_reflect::ComponentSchemaVersion::ONE,
            raw: RawRon::from_ron("()").unwrap(),
        }),
    );
    let mut wrong = instance.clone();
    wrong.components.clear();
    assert!(source.clone().migrate_camera_tracks().is_err());
    assert!(
        source
            .clone()
            .migrate_camera_tracks_with_bindings(|_| vec![&instance, &wrong])
            .is_err()
    );
    let migrated = source
        .migrate_camera_tracks_with_bindings(|name| {
            assert_eq!(name, &target);
            vec![&instance]
        })
        .unwrap();
    let expected = [
        shake("nara.CameraShake", |v| Value::Vec3(v.extend(0.))),
        cut,
    ];
    assert_eq!(migrated.tracks, expected);
    assert_eq!(migrated.migrate_camera_tracks().unwrap().tracks, expected);
}

#[cfg(feature = "runtime")]
#[path = "timeline_portable.rs"]
mod portable;
