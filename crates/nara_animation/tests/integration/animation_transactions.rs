use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nara_animation::{
    AnimationPlayer, AnimationPlugin, AnimationTargetEntities, Easing, KeyframeValue,
    PreparedPropertyWrite, PropertyAnimationClip, PropertyAnimationError, PropertyAnimationEvent,
    PropertyAppliers, PropertyKeyframe, PropertyMarker, PropertyPlaybackMode, PropertyTrack,
    SPRITE_COMPONENT_ID, Tween2d, TweenEvent, TweenPlugin,
    graph::{
        AnimationEvent, AnimationGraph, AnimationGraphError, AnimationGraphPlayer, AnimationNode,
        AnimationPlayId, AnimationState, AnimationStateEvent, ClipNode, StateMachineNode,
    },
    validate_prepared_animation,
};
use nara_app::{App, CoreStage, FixedMessage, FixedTime, FixedUpdateSet, SimClock};
use nara_asset::{
    AssetAppExt, AssetError, AssetEvents, AssetLoadError, AssetPlugin, AssetStates, Assets, Handle,
    NpakEntryKind, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetSource, add_asset,
    load_asset_sync,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::{AssetId, Color, EntityUuid, Quat, Vec2, Vec3, Vec4};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, MessageReader, Messages, Res, ResMut, Resource,
    bevy_ecs::lifecycle::HookContext, bevy_ecs::world::DeferredWorld,
};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentRegistryPlugin, ComponentSchemaCatalog, ComponentTypeId, Schema,
};
use nara_scene::{
    RegisterSceneComponent, SceneManager, ScenePlugin,
    authoring::{SceneDocument, SceneEntity},
    components::{AnimationSource, Camera2dSource},
    cook::cook_flattened_scene,
    cooked::{CookedRegistry, CookedScene, UnknownComponentPolicy},
    spatial::{MorphWeights3d, Transform2d, Transform3d, Visibility},
    switch_scene_sync,
};
use uuid::Uuid;

const STEP: Duration = Duration::from_millis(10);

#[derive(Component, Default, Schema)]
#[schema(crate = "nara_reflect", id = "test.AnimatedFields", version = 1)]
struct AnimatedFields {
    position: Vec2,
    u8_value: Option<u8>,
    u16_value: Option<u16>,
    u32_value: Option<u32>,
    u64_value: Option<u64>,
    nested: Vec<Option<u16>>,
    #[schema(read_only)]
    read_only: i32,
    #[schema(skip)]
    runtime_value: String,
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        AnimationPlugin,
        TweenPlugin,
    ))
    .unwrap();
    app.register_scene_component::<AnimatedFields>().unwrap();
    app
}

fn track(
    component: &str,
    path: &str,
    values: impl IntoIterator<Item = (Duration, KeyframeValue)>,
) -> PropertyTrack {
    PropertyTrack::new(
        None,
        ComponentTypeId::new(component),
        path.parse().unwrap(),
        values
            .into_iter()
            .map(|(time, value)| PropertyKeyframe::new(time, value, Easing::Linear))
            .collect(),
    )
    .unwrap()
}

fn marked_clip(tracks: Vec<PropertyTrack>) -> PropertyAnimationClip {
    PropertyAnimationClip::new(
        STEP * 2,
        PropertyPlaybackMode::Once,
        tracks,
        ["first", "finish"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| PropertyMarker {
                time: STEP * (index as u32 + 1),
                name: name.into(),
            })
            .collect(),
    )
    .unwrap()
}

fn translation() -> PropertyTrack {
    track(
        Transform2d::COMPONENT_ID,
        "translation.x",
        [
            (Duration::ZERO, KeyframeValue::F32(0.0)),
            (STEP * 2, KeyframeValue::F32(8.0)),
        ],
    )
}

#[derive(Component)]
struct PresentationReady;

#[test]
fn waiting_typed_tracks_preserve_player_and_tween_samples_until_ready() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let mut appliers = world.resource_mut::<PropertyAppliers>();
    for component in [SPRITE_COMPONENT_ID, "test.Presentation"] {
        appliers.register_prepared(
            component,
            |world, entity, _, _| {
                Ok(if world.get::<PresentationReady>(entity).is_some() {
                    PreparedPropertyWrite::Unchanged
                } else {
                    PreparedPropertyWrite::Waiting
                })
            },
            |_, _, _| Ok(true),
        );
    }
    let clip = add_asset(
        world,
        marked_clip(vec![
            translation(),
            track(
                "test.Presentation",
                "tint",
                [(Duration::ZERO, KeyframeValue::Color(Color::WHITE))],
            ),
        ]),
    )
    .unwrap();
    let player = world
        .spawn((Transform2d::default(), AnimationPlayer::new(clip)))
        .id();
    let tween = world
        .spawn((
            Transform2d::default(),
            Tween2d::new(STEP * 2, Easing::Linear)
                .with_translation(Vec2::ZERO, Vec2::splat(8.0))
                .with_tint(Color::WHITE, Color::WHITE),
        ))
        .id();
    let mut events = app
        .world()
        .resource::<Messages<PropertyAnimationEvent>>()
        .get_cursor_current();

    for _ in 0..2 {
        app.step_fixed(STEP).unwrap();
        assert_eq!(
            app.world()
                .get::<AnimationPlayer>(player)
                .unwrap()
                .elapsed(),
            Duration::ZERO
        );
        for entity in [player, tween] {
            assert_eq!(
                app.world()
                    .get::<Transform2d>(entity)
                    .unwrap()
                    .translation
                    .x,
                0.0
            );
        }
        assert_eq!(events.read(app.world().resource()).count(), 0);
    }
    for entity in [player, tween] {
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .insert(PresentationReady);
    }
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<AnimationPlayer>(player)
            .unwrap()
            .elapsed(),
        STEP
    );
    assert!(!app.world().get::<Tween2d>(tween).unwrap().is_finished());
    for entity in [player, tween] {
        assert_eq!(
            app.world()
                .get::<Transform2d>(entity)
                .unwrap()
                .translation
                .x,
            4.0
        );
    }
    assert_eq!(
        events
            .read(app.world().resource())
            .cloned()
            .collect::<Vec<_>>(),
        [PropertyAnimationEvent::Marker {
            entity: player,
            clip,
            clock: SimClock::Fixed,
            name: "first".into()
        },]
    );
}

#[test]
fn a_failing_schema_track_keeps_earlier_values_ticks_and_recoverable_markers() {
    let mut app = app();
    let make_clip = |end| {
        marked_clip(vec![
            translation(),
            track(
                AnimatedFields::COMPONENT_ID,
                "position.x",
                [
                    (Duration::ZERO, KeyframeValue::F32(0.0)),
                    (STEP * 2, KeyframeValue::F32(6.0)),
                ],
            ),
            track(
                AnimatedFields::COMPONENT_ID,
                "u8_value",
                [
                    (Duration::ZERO, KeyframeValue::I64(4)),
                    (STEP * 2, KeyframeValue::I64(end)),
                ],
            ),
        ])
    };
    let world = app.world_mut().unwrap();
    let clip = add_asset(world, make_clip(256)).unwrap();
    let entity = world
        .spawn((
            Transform2d::default(),
            AnimationPlayer::new(clip),
            AnimatedFields::default(),
        ))
        .id();
    let mut events = app
        .world()
        .resource::<Messages<PropertyAnimationEvent>>()
        .get_cursor_current();
    app.step_fixed(STEP).unwrap();
    assert_eq!(events.read(app.world().resource()).count(), 1);
    let tick = app
        .world()
        .entity(entity)
        .get_change_ticks::<AnimatedFields>()
        .unwrap()
        .changed;

    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let player = world.get::<AnimationPlayer>(entity).unwrap();
    assert!(matches!(
        player.error(),
        Some(PropertyAnimationError::Schema(_))
    ));
    assert!(!player.is_playing());
    assert_eq!(player.elapsed(), STEP);
    assert_eq!(world.get::<Transform2d>(entity).unwrap().translation.x, 4.0);
    let fields = world.get::<AnimatedFields>(entity).unwrap();
    assert_eq!(fields.position.x, 3.0);
    assert_eq!(fields.u8_value, Some(4));
    assert_eq!(
        world
            .entity(entity)
            .get_change_ticks::<AnimatedFields>()
            .unwrap()
            .changed,
        tick
    );
    assert_eq!(events.read(world.resource()).count(), 0);

    let world = app.world_mut().unwrap();
    world
        .resource_mut::<Assets<PropertyAnimationClip>>()
        .insert(clip, make_clip(5));
    world.get_mut::<AnimationPlayer>(entity).unwrap().resume();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<AnimatedFields>(entity).unwrap().u8_value,
        Some(5)
    );
    assert_eq!(
        events
            .read(app.world().resource())
            .cloned()
            .collect::<Vec<_>>(),
        [
            PropertyAnimationEvent::Marker {
                entity,
                clip,
                clock: SimClock::Fixed,
                name: "finish".into()
            },
            PropertyAnimationEvent::Completed {
                entity,
                clip,
                clock: SimClock::Fixed
            },
        ]
    );
}

#[test]
fn schema_tracks_compose_native_fields_and_preserve_skipped_state() {
    let mut app = app();
    let mut tracks = vec![
        track(
            AnimatedFields::COMPONENT_ID,
            "position",
            [(Duration::ZERO, KeyframeValue::Vec2(Vec2::splat(9.0)))],
        ),
        track(
            AnimatedFields::COMPONENT_ID,
            "position.x",
            [(Duration::ZERO, KeyframeValue::F32(0.0))],
        ),
    ];
    for path in [
        "u8_value",
        "u16_value",
        "u32_value",
        "u64_value",
        "nested[0]",
    ] {
        tracks.push(track(
            AnimatedFields::COMPONENT_ID,
            path,
            [(Duration::ZERO, KeyframeValue::I64(7))],
        ));
    }
    let world = app.world_mut().unwrap();
    let clip = add_asset(world, marked_clip(tracks)).unwrap();
    let entity = world
        .spawn((
            AnimationPlayer::new(clip),
            AnimatedFields {
                nested: vec![None],
                runtime_value: "keep me".into(),
                ..AnimatedFields::default()
            },
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let fields = app.world().get::<AnimatedFields>(entity).unwrap();
    assert_eq!(fields.position, Vec2::new(0.0, 9.0));
    assert_eq!(fields.runtime_value, "keep me");
    assert_eq!(fields.u8_value, Some(7));
    assert_eq!(fields.u16_value, Some(7));
    assert_eq!(fields.u32_value, Some(7));
    assert_eq!(fields.u64_value, Some(7));
    assert_eq!(fields.nested, [Some(7)]);
}

fn constant_3d(component: &str, path: &str, value: KeyframeValue) -> PropertyTrack {
    track(component, path, [(Duration::ZERO, value)])
}

#[test]
fn typed_3d_tracks_compose_in_track_order_and_reuse_morph_storage() {
    const WEIGHTS: u32 = 512;
    let mut app = app();
    let world = app.world_mut().unwrap();
    let morph = MorphWeights3d::COMPONENT_ID;
    let transform = Transform3d::COMPONENT_ID;
    let alias = entity_id(7);
    let mut tracks: Vec<_> = (0..WEIGHTS)
        .map(|i| constant_3d(morph, &format!("weights[{i}]"), KeyframeValue::F32(0.5)))
        .collect();
    let mut last = constant_3d(morph, "weights[0]", KeyframeValue::F32(0.0));
    last.target_child = Some(alias);
    tracks.extend([
        last,
        constant_3d(
            transform,
            "translation",
            KeyframeValue::Vec3(Vec3::splat(2.0)),
        ),
        constant_3d(transform, "translation.z", KeyframeValue::F32(4.0)),
        constant_3d(transform, "rotation", KeyframeValue::Vec4(Vec4::W)),
        constant_3d(transform, "rotation.y", KeyframeValue::F32(0.75)),
    ]);
    let clip = add_asset(world, marked_clip(tracks)).unwrap();
    let mut weights = vec![0.0; WEIGHTS as usize + 1];
    weights[WEIGHTS as usize] = -0.25;
    let storage = weights.as_ptr();
    let entity = world
        .spawn((
            AnimationPlayer::new(clip),
            Transform3d::default(),
            MorphWeights3d { weights },
        ))
        .id();
    world
        .entity_mut(entity)
        .insert(AnimationTargetEntities::new(
            [(alias, entity)].into_iter().collect(),
        ));

    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let weights = &world.get::<MorphWeights3d>(entity).unwrap().weights;
    assert_eq!(weights.as_ptr(), storage);
    assert_eq!(weights[0], 0.0);
    assert_eq!(weights[WEIGHTS as usize], -0.25);
    assert!(
        weights[1..WEIGHTS as usize]
            .iter()
            .all(|&weight| weight == 0.5)
    );
    let transform = world.get::<Transform3d>(entity).unwrap();
    assert_eq!(transform.translation, Vec3::new(2.0, 2.0, 4.0));
    assert_eq!(transform.rotation, Quat::from_xyzw(0.0, 0.75, 0.0, 1.0));
    let tick = world
        .entity(entity)
        .get_change_ticks::<MorphWeights3d>()
        .unwrap()
        .changed;
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .entity(entity)
            .get_change_ticks::<MorphWeights3d>()
            .unwrap()
            .changed,
        tick
    );
}

#[test]
fn an_invalid_late_morph_index_rolls_back_the_typed_batch() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let alias = entity_id(7);
    let morph = MorphWeights3d::COMPONENT_ID;
    let mut invalid = constant_3d(morph, "weights[2]", KeyframeValue::F32(1.0));
    invalid.target_child = Some(alias);
    let clip = add_asset(
        world,
        marked_clip(vec![
            constant_3d(morph, "weights[0]", KeyframeValue::F32(1.0)),
            constant_3d(
                Transform3d::COMPONENT_ID,
                "scale",
                KeyframeValue::Vec3(Vec3::splat(2.0)),
            ),
            invalid,
        ]),
    )
    .unwrap();
    let entity = world
        .spawn((
            AnimationPlayer::new(clip),
            Transform3d::default(),
            MorphWeights3d {
                weights: vec![0.25, 0.5],
            },
        ))
        .id();
    world
        .entity_mut(entity)
        .insert(AnimationTargetEntities::new(
            [(alias, entity)].into_iter().collect(),
        ));
    let mut events = world
        .resource::<Messages<PropertyAnimationEvent>>()
        .get_cursor_current();

    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert_eq!(
        world.get::<Transform3d>(entity),
        Some(&Transform3d::IDENTITY)
    );
    assert_eq!(
        world.get::<MorphWeights3d>(entity).unwrap().weights,
        [0.25, 0.5]
    );
    let player = world.get::<AnimationPlayer>(entity).unwrap();
    assert_eq!(player.elapsed(), Duration::ZERO);
    assert!(matches!(
        player.error(),
        Some(PropertyAnimationError::Schema(
            ComponentCodecError::FieldPath(ComponentFieldPathError::IndexOutOfBounds {
                index: 2,
                len: 2,
                ..
            })
        ))
    ));
    assert_eq!(events.read(world.resource()).count(), 0);
}

#[test]
fn prepared_morph_writer_composes_with_typed_index_fallbacks() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let component = MorphWeights3d::COMPONENT_ID;
    world.resource_mut::<PropertyAppliers>().register_prepared(
        component,
        |world, entity, path, _| {
            use ComponentFieldPathSegment::{Field, Index};
            if !matches!(path.segments(), [Field(field), Index(1)] if field == "weights") {
                return Ok(PreparedPropertyWrite::Unhandled);
            }
            let before = world.get::<MorphWeights3d>(entity).unwrap().clone();
            Ok(PreparedPropertyWrite::reversible(
                move |world| {
                    let Some(mut morph) = world.get_mut::<MorphWeights3d>(entity) else {
                        return false;
                    };
                    if morph.weights.len() < 2 {
                        return false;
                    }
                    morph.weights[1] = morph.weights[0] * 3.0;
                    true
                },
                move |world| {
                    if let Some(mut morph) = world.get_mut::<MorphWeights3d>(entity) {
                        *morph = before;
                    }
                },
            ))
        },
        |_, _, _| Ok(false),
    );
    let clip = add_asset(
        world,
        marked_clip(vec![
            constant_3d(component, "weights[0]", KeyframeValue::F32(2.0)),
            constant_3d(component, "weights[1]", KeyframeValue::F32(0.0)),
            constant_3d(component, "weights[2]", KeyframeValue::F32(5.0)),
        ]),
    )
    .unwrap();
    let entity = world
        .spawn((
            AnimationPlayer::new(clip),
            MorphWeights3d {
                weights: vec![0.0; 3],
            },
        ))
        .id();

    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<MorphWeights3d>(entity).unwrap().weights,
        [2.0, 6.0, 5.0]
    );
}

#[test]
fn an_equal_read_only_keyframe_reports_an_error_without_marking_the_component_changed() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_asset(
        world,
        marked_clip(vec![track(
            AnimatedFields::COMPONENT_ID,
            "read_only",
            [(Duration::ZERO, KeyframeValue::I64(0))],
        )]),
    )
    .unwrap();
    let entity = world
        .spawn((AnimationPlayer::new(clip), AnimatedFields::default()))
        .id();
    let tick = world
        .entity(entity)
        .get_change_ticks::<AnimatedFields>()
        .unwrap()
        .changed;
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert!(
        matches!(world.get::<AnimationPlayer>(entity).unwrap().error(),
            Some(PropertyAnimationError::Schema(ComponentCodecError::ReadOnlyField { field })) if field == "read_only"
        )
    );
    assert_eq!(
        world
            .entity(entity)
            .get_change_ticks::<AnimatedFields>()
            .unwrap()
            .changed,
        tick
    );
}

#[test]
fn waiting_discards_prepared_writes_and_retries_without_advancing() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let mut appliers = world.resource_mut::<PropertyAppliers>();
    appliers.register_prepared(
        AnimatedFields::COMPONENT_ID,
        |_, entity, path, value| {
            let KeyframeValue::F32(y) = *value else {
                return Err(PropertyAnimationError::WrongValue(path.clone()));
            };
            Ok(PreparedPropertyWrite::Ready(Box::new(move |world| {
                world.get_mut::<AnimatedFields>(entity).unwrap().position.y = y;
            })))
        },
        |_, _, _| Ok(true),
    );
    appliers.register_prepared(
        "test.Waiting",
        |world, entity, _, _| {
            Ok(if world.get::<PresentationReady>(entity).is_some() {
                PreparedPropertyWrite::Unchanged
            } else {
                PreparedPropertyWrite::Waiting
            })
        },
        |_, _, _| Ok(true),
    );
    let clip = add_asset(
        world,
        marked_clip(vec![
            translation(),
            track(
                AnimatedFields::COMPONENT_ID,
                "position.y",
                [(Duration::ZERO, KeyframeValue::F32(2.0))],
            ),
            track(
                "test.Waiting",
                "ready",
                [(Duration::ZERO, KeyframeValue::Bool(true))],
            ),
        ]),
    )
    .unwrap();
    let entity = world
        .spawn((
            AnimationPlayer::new(clip),
            Transform2d::default(),
            AnimatedFields::default(),
        ))
        .id();
    let changed = world
        .entity(entity)
        .get_change_ticks::<Transform2d>()
        .unwrap()
        .changed;
    let mut events = world
        .resource::<Messages<PropertyAnimationEvent>>()
        .get_cursor_current();

    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert_eq!(
        world.get::<AnimationPlayer>(entity).unwrap().elapsed(),
        Duration::ZERO
    );
    assert_eq!(world.get::<Transform2d>(entity).unwrap().translation.x, 0.0);
    assert_eq!(world.get::<AnimatedFields>(entity).unwrap().position.y, 0.0);
    assert_eq!(
        world
            .entity(entity)
            .get_change_ticks::<Transform2d>()
            .unwrap()
            .changed,
        changed
    );
    assert_eq!(events.read(world.resource()).count(), 0);

    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(PresentationReady);
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert_eq!(
        world.get::<AnimationPlayer>(entity).unwrap().elapsed(),
        STEP
    );
    assert_eq!(world.get::<Transform2d>(entity).unwrap().translation.x, 4.0);
    assert_eq!(world.get::<AnimatedFields>(entity).unwrap().position.y, 2.0);
    assert_eq!(
        events.read(world.resource()).cloned().collect::<Vec<_>>(),
        [PropertyAnimationEvent::Marker {
            entity,
            clip,
            clock: SimClock::Fixed,
            name: "first".into(),
        }]
    );
}

#[test]
fn prepared_writer_observes_preceding_typed_and_schema_commits() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    world.resource_mut::<PropertyAppliers>().register_prepared(
        "test.Custom",
        |world, entity, _, _| {
            let before = world.get::<AnimatedFields>(entity).unwrap().position.y;
            Ok(PreparedPropertyWrite::reversible(
                move |world| {
                    let Some(weight) = world
                        .get::<MorphWeights3d>(entity)
                        .and_then(|morph| morph.weights.first().copied())
                    else {
                        return false;
                    };
                    let Some(mut fields) = world.get_mut::<AnimatedFields>(entity) else {
                        return false;
                    };
                    fields.position.y = fields.position.x * weight;
                    true
                },
                move |world| {
                    if let Some(mut fields) = world.get_mut::<AnimatedFields>(entity) {
                        fields.position.y = before;
                    }
                },
            ))
        },
        |_, _, _| Ok(true),
    );
    let clip = add_asset(
        world,
        marked_clip(vec![
            constant_3d(
                MorphWeights3d::COMPONENT_ID,
                "weights[0]",
                KeyframeValue::F32(3.0),
            ),
            track(
                AnimatedFields::COMPONENT_ID,
                "position.x",
                [(Duration::ZERO, KeyframeValue::F32(2.0))],
            ),
            track(
                "test.Custom",
                "position",
                [(Duration::ZERO, KeyframeValue::F32(0.0))],
            ),
        ]),
    )
    .unwrap();
    let entity = world
        .spawn((
            AnimatedFields::default(),
            MorphWeights3d { weights: vec![0.0] },
            AnimationPlayer::new(clip),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<AnimatedFields>(entity).unwrap().position,
        Vec2::new(2.0, 6.0)
    );
}

#[test]
fn a_prepared_writer_replacing_a_tween_keeps_the_replacement_and_its_timing() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    world.resource_mut::<PropertyAppliers>().register_prepared(
        SPRITE_COMPONENT_ID,
        |_, entity, _, _| {
            Ok(PreparedPropertyWrite::reversible(
                move |world| {
                    world.entity_mut(entity).insert(
                        Tween2d::new(STEP, Easing::Linear)
                            .with_translation(Vec2::ZERO, Vec2::splat(6.0)),
                    );
                    true
                },
                |_| {},
            ))
        },
        |_, _, _| Ok(true),
    );
    let entity = world
        .spawn((
            Transform2d::default(),
            Tween2d::new(STEP, Easing::Linear)
                .with_delay(STEP * 2)
                .with_tint(Color::WHITE, Color::WHITE)
                .with_translation(Vec2::ZERO, Vec2::splat(100.0)),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let original = app.world().get::<Tween2d>(entity).unwrap().id().unwrap();
    let mut events = app
        .world()
        .resource::<Messages<TweenEvent>>()
        .get_cursor_current();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        events
            .read(app.world().resource())
            .cloned()
            .collect::<Vec<_>>(),
        [TweenEvent::Cancelled {
            id: original,
            entity,
            clock: SimClock::Fixed
        },]
    );
    let replacement = app.world().get::<Tween2d>(entity).unwrap();
    assert!(!replacement.is_finished());
    assert_eq!(replacement.id(), None);
    assert_eq!(
        app.world().get::<Transform2d>(entity).unwrap().translation,
        Vec2::ZERO
    );
    app.step_fixed(STEP).unwrap();
    let id = app.world().get::<Tween2d>(entity).unwrap().id().unwrap();
    assert_ne!(id, original);
    assert_eq!(
        app.world()
            .get::<Transform2d>(entity)
            .unwrap()
            .translation
            .x,
        6.0
    );
    assert_eq!(
        events
            .read(app.world().resource())
            .cloned()
            .collect::<Vec<_>>(),
        [TweenEvent::Completed {
            id,
            entity,
            clock: SimClock::Fixed
        }]
    );
}

#[test]
fn player_callbacks_can_redirect_single_and_blended_samples_before_later_writes() {
    #[derive(Clone, Copy)]
    enum Command {
        Play,
        Restart,
        Seek,
    }

    #[derive(Resource)]
    struct Callback {
        command: Command,
        replacement: Handle<PropertyAnimationClip>,
        later_writes: usize,
    }

    for blended in [false, true] {
        for command in [Command::Play, Command::Restart, Command::Seek] {
            let mut app = app();
            let world = app.world_mut().unwrap();
            let make_clip = || {
                marked_clip(vec![
                    track(
                        "test.AControl",
                        "value",
                        [(Duration::ZERO, KeyframeValue::F32(3.0))],
                    ),
                    track(
                        "test.ZLater",
                        "value",
                        [(Duration::ZERO, KeyframeValue::F32(5.0))],
                    ),
                ])
            };
            let clip = add_asset(world, make_clip()).unwrap();
            let blend = add_asset(world, make_clip()).unwrap();
            let replacement = add_asset(world, marked_clip(vec![translation()])).unwrap();
            world.insert_resource(Callback {
                command,
                replacement,
                later_writes: 0,
            });
            let mut appliers = world.resource_mut::<PropertyAppliers>();
            appliers.register_prepared(
                "test.AControl",
                |world, entity, _, _| {
                    let before = world.get::<AnimatedFields>(entity).unwrap().position;
                    Ok(PreparedPropertyWrite::reversible(
                        move |world| {
                            world.get_mut::<AnimatedFields>(entity).unwrap().position.x = 3.0;
                            let callback = world.resource::<Callback>();
                            let (command, replacement) = (callback.command, callback.replacement);
                            let mut player = world.get_mut::<AnimationPlayer>(entity).unwrap();
                            match command {
                                Command::Play => player.play(replacement),
                                Command::Restart => player.restart(),
                                Command::Seek => player.seek(STEP * 2),
                            }
                            true
                        },
                        move |world| {
                            world.get_mut::<AnimatedFields>(entity).unwrap().position = before
                        },
                    ))
                },
                |_, _, _| Ok(true),
            );
            appliers.register_prepared(
                "test.ZLater",
                |_, _, _, _| {
                    Ok(PreparedPropertyWrite::reversible(
                        |world| {
                            world.resource_mut::<Callback>().later_writes += 1;
                            true
                        },
                        |_| {},
                    ))
                },
                |_, _, _| Ok(true),
            );
            let mut player = AnimationPlayer::new(clip);
            if blended {
                player.play_weighted([(clip, 1.0), (blend, 1.0)]).unwrap();
            }
            let entity = world.spawn((player, AnimatedFields::default())).id();
            app.step_fixed(STEP).unwrap();
            let world = app.world();
            assert_eq!(world.resource::<Callback>().later_writes, 0);
            assert_eq!(
                world.get::<AnimatedFields>(entity).unwrap().position,
                Vec2::ZERO
            );
            assert!(
                world
                    .resource::<Messages<PropertyAnimationEvent>>()
                    .is_empty()
            );
            let player = world.get::<AnimationPlayer>(entity).unwrap();
            assert!(player.error().is_none());
            match command {
                Command::Play => assert_eq!(player.clip(), replacement),
                Command::Restart => assert_eq!(player.elapsed(), Duration::ZERO),
                Command::Seek => assert_eq!(player.elapsed(), STEP * 2),
            }
        }
    }
}

#[test]
fn a_write_only_property_rejects_a_multi_write_sample_before_side_effects() {
    #[derive(Default, Resource)]
    struct Writes(usize);

    let mut app = app();
    let world = app.world_mut().unwrap();
    world.init_resource::<Writes>();
    world.resource_mut::<PropertyAppliers>().register_prepared(
        "test.WriteOnly",
        |_, _, _, _| {
            Ok(PreparedPropertyWrite::Ready(Box::new(|world| {
                world.resource_mut::<Writes>().0 += 1;
            })))
        },
        |_, _, _| Ok(true),
    );
    let clip = add_asset(
        world,
        marked_clip(vec![
            translation(),
            track(
                "test.WriteOnly",
                "value",
                [(Duration::ZERO, KeyframeValue::F32(3.0))],
            ),
        ]),
    )
    .unwrap();
    let player = world
        .spawn((AnimationPlayer::new(clip), Transform2d::IDENTITY))
        .id();
    let tween = world
        .spawn((
            Transform2d::IDENTITY,
            Tween2d::new(STEP, Easing::Linear)
                .with_translation(Vec2::ZERO, Vec2::X)
                .with_property(
                    "test.WriteOnly",
                    "value",
                    KeyframeValue::F32(0.0),
                    KeyframeValue::F32(1.0),
                ),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let error = PropertyAnimationError::UnrestorableProperty {
        component: ComponentTypeId::new("test.WriteOnly"),
        path: "value".parse().unwrap(),
    };
    assert_eq!(world.resource::<Writes>().0, 0);
    assert_eq!(
        world.get::<AnimationPlayer>(player).unwrap().error(),
        Some(&error)
    );
    assert_eq!(world.get::<Tween2d>(tween).unwrap().error(), Some(&error));
    for entity in [player, tween] {
        assert_eq!(
            world.get::<Transform2d>(entity).unwrap().translation,
            Vec2::ZERO
        );
    }
}

#[test]
fn fixed_animation_messages_and_ids_match_between_single_and_catch_up_frames() {
    #[derive(Debug, PartialEq)]
    struct Tick {
        time: u64,
        properties: Vec<String>,
        graph: Vec<(String, AnimationPlayId)>,
        states: Vec<String>,
        tweens: Vec<TweenEvent>,
    }

    #[derive(Default, Resource)]
    struct Trace(Vec<Tick>);

    let run = |catch_up| {
        let mut app = app();
        app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
        let world = app.world_mut().unwrap();
        world.init_resource::<Trace>();
        let clip = add_asset(world, marked_clip(vec![])).unwrap();
        let graph = AnimationGraph::new(
            AnimationNode::StateMachine(StateMachineNode {
                initial: 0,
                aliases: vec![],
                transitions: vec![],
                states: vec![AnimationState {
                    on_enter: vec!["entered".into()],
                    ..AnimationState::new("run", ClipNode::new(clip).into())
                }],
            }),
            [],
        )
        .unwrap();
        let graph = add_asset(world, graph).unwrap();
        world.spawn(AnimationGraphPlayer::new(graph));
        world.spawn(AnimationPlayer::new(clip));
        world.spawn(Tween2d::new(STEP, Easing::Linear));
        let mut real = AnimationPlayer::new(clip);
        real.clock = SimClock::Real;
        world.spawn(real);
        app.add_systems(
            CoreStage::FixedUpdate,
            (|time: Res<FixedTime>,
              mut properties: MessageReader<FixedMessage<PropertyAnimationEvent>>,
              mut graph: MessageReader<FixedMessage<AnimationEvent>>,
              mut states: MessageReader<FixedMessage<AnimationStateEvent>>,
              mut tweens: MessageReader<FixedMessage<TweenEvent>>,
              mut trace: ResMut<Trace>| {
                trace.0.push(Tick {
                    time: time.tick(),
                    properties: properties
                        .read()
                        .map(|event| match &event.0 {
                            PropertyAnimationEvent::Marker { name, clock, .. } => {
                                assert_eq!(*clock, SimClock::Fixed);
                                name.clone()
                            }
                            PropertyAnimationEvent::Completed { clock, .. } => {
                                assert_eq!(*clock, SimClock::Fixed);
                                "completed".into()
                            }
                        })
                        .collect(),
                    graph: graph
                        .read()
                        .map(|event| (event.0.marker_name.clone(), event.0.play_id))
                        .collect(),
                    states: states
                        .read()
                        .map(|event| {
                            assert_eq!(event.0.clock, SimClock::Fixed);
                            event.0.name.clone()
                        })
                        .collect(),
                    tweens: tweens.read().map(|event| event.0.clone()).collect(),
                });
            })
            .in_set(FixedUpdateSet::Finalize),
        )
        .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().resource::<Trace>().0.is_empty());
        if catch_up {
            app.update_with_delta(STEP * 3).unwrap();
        } else {
            for _ in 0..3 {
                app.update_with_delta(STEP).unwrap();
                app.update_with_delta(Duration::ZERO).unwrap();
            }
        }
        app.world_mut()
            .unwrap()
            .remove_resource::<Trace>()
            .unwrap()
            .0
    };
    let trace = run(false);
    assert_eq!(trace, run(true));
    assert_eq!(trace.len(), 3);
    assert_eq!(trace[0].properties, ["first"]);
    assert_eq!(trace[0].states, ["entered"]);
    assert_eq!(trace[0].graph[0].0, "first");
    assert!(matches!(
        trace[0].tweens[..],
        [TweenEvent::Completed {
            clock: SimClock::Fixed,
            ..
        }]
    ));
    assert_eq!(trace[1].properties, ["finish", "completed"]);
    assert_eq!(trace[1].graph[0].0, "finish");
    assert_eq!(trace[1].graph[0].1, trace[0].graph[0].1);
    assert!(trace[1].states.is_empty());
    assert!(trace[1].tweens.is_empty());
    assert!(trace[2].properties.is_empty());
    assert!(trace[2].graph.is_empty());
}

fn asset_id(number: u128) -> AssetId {
    AssetId::try_from_uuid(Uuid::from_u128(number)).unwrap()
}

fn entity_id(number: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::from_u128(number)).unwrap()
}

#[test]
fn source_lifecycle_preserves_manual_playback_and_restarts_a_completed_resident_clip() {
    let mut app = app();
    let source = asset_id(1);
    let mut files = MemoryAssetSource::new();
    files
        .insert(
            &asset_id_path(source),
            marked_clip(vec![translation()]).encode_cooked().unwrap(),
        )
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [(source, NpakEntryKind::PropertyAnimation)],
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let authored = load_asset_sync::<PropertyAnimationClip>(world, source).unwrap();
    let manual = add_asset(world, marked_clip(vec![])).unwrap();
    let source = AnimationSource { clip: source };
    let attached = world
        .spawn((
            Transform2d::default(),
            source.clone(),
            AnimationPlayer::new(authored),
        ))
        .id();
    let overridden = world
        .spawn((
            Transform2d::default(),
            source.clone(),
            AnimationPlayer::new(authored),
        ))
        .id();
    let generated = world.spawn((Transform2d::default(), source)).id();
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationPlayer>(overridden)
        .unwrap()
        .play(manual);
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<AnimationPlayer>(overridden)
            .unwrap()
            .clip(),
        manual
    );
    assert!(
        !app.world()
            .get::<AnimationPlayer>(generated)
            .unwrap()
            .is_playing()
    );

    let world = app.world_mut().unwrap();
    world
        .resource_mut::<Assets<PropertyAnimationClip>>()
        .insert(
            authored,
            marked_clip(vec![track(
                Transform2d::COMPONENT_ID,
                "translation.y",
                [(Duration::ZERO, KeyframeValue::F32(3.0))],
            )]),
        );
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<AnimationPlayer>(generated)
            .unwrap()
            .elapsed(),
        STEP
    );
    assert_eq!(
        app.world()
            .get::<Transform2d>(generated)
            .unwrap()
            .translation
            .y,
        3.0
    );
    assert_eq!(
        app.world()
            .get::<AnimationPlayer>(overridden)
            .unwrap()
            .clip(),
        manual
    );
    for entity in [attached, overridden, generated] {
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<AnimationSource>();
    }
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<AnimationPlayer>(attached).unwrap().clip(),
        authored
    );
    assert_eq!(
        app.world()
            .get::<AnimationPlayer>(overridden)
            .unwrap()
            .clip(),
        manual
    );
    assert!(app.world().get::<AnimationPlayer>(generated).is_none());
}

struct CountingClipSource {
    bytes: Vec<u8>,
    requests: Arc<AtomicUsize>,
}

impl RuntimeAssetBackend for CountingClipSource {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }

    fn read_asset(&self, _: AssetId, _: Option<NpakEntryKind>) -> Result<Vec<u8>, AssetLoadError> {
        Ok(self.bytes.clone())
    }

    fn validate_kind(&self, _: AssetId, _: NpakEntryKind) -> Result<(), AssetError> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[test]
fn a_removed_slot_is_requested_once_across_exact_steps_and_service_polls() {
    let mut app = app();
    let id = asset_id(1);
    let requests = Arc::new(AtomicUsize::new(0));
    app.set_asset_source(RuntimeAssetSource::new(CountingClipSource {
        bytes: marked_clip(vec![]).encode_cooked().unwrap(),
        requests: Arc::clone(&requests),
    }))
    .unwrap();
    let world = app.world_mut().unwrap();
    let clip = load_asset_sync::<PropertyAnimationClip>(world, id).unwrap();
    let entity = world.spawn(AnimationSource { clip: id }).id();
    app.step_fixed(STEP).unwrap();
    let before = requests.load(Ordering::Relaxed);

    app.world_mut().unwrap().resource_scope(
        |world, mut assets: nara_ecs::Mut<Assets<PropertyAnimationClip>>| {
            world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
                assert!(
                    assets
                        .remove_with_state(
                            clip,
                            &mut states,
                            &mut world.resource_mut::<AssetEvents>()
                        )
                        .unwrap()
                        .is_some()
                );
            });
        },
    );
    let mut resident_ticks = 0;
    for tick in 0..4 {
        app.step_fixed(STEP).unwrap();
        assert_eq!(requests.load(Ordering::Relaxed), before + 1);
        let resident = app
            .world()
            .resource::<Assets<PropertyAnimationClip>>()
            .get(clip)
            .is_some();
        if tick == 0 {
            assert!(
                !resident,
                "the first exact step queues the request after polling"
            );
        }
        resident_ticks += u32::from(resident);
        // Keep the last committed sample while evicted, then play from the first sample again.
        assert_eq!(
            app.world()
                .get::<AnimationPlayer>(entity)
                .unwrap()
                .elapsed(),
            STEP * resident_ticks.clamp(1, 2)
        );
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(requests.load(Ordering::Relaxed), before + 1);
}

fn scene_fixture() -> Vec<u8> {
    let mut document = SceneDocument::new(asset_id(1).to_string().parse().unwrap());
    let mut owner = SceneEntity::new(entity_id(1), "Player");
    owner.set(&Visibility::Visible).unwrap();
    owner.set(&Camera2dSource::default()).unwrap();
    owner.set(&Transform3d::default()).unwrap();
    owner
        .set(&MorphWeights3d {
            weights: vec![0.0, 0.25],
        })
        .unwrap();
    let mut child = SceneEntity::new(entity_id(2), "Target");
    child.parent = Some(owner.id);
    child.set(&AnimatedFields::default()).unwrap();
    document.entities.extend([owner, child]);
    let catalog =
        ComponentSchemaCatalog::from_components([AnimatedFields::type_schema().unwrap()]).unwrap();
    cook_flattened_scene(&document, &catalog).unwrap().bytes
}

#[test]
fn prepared_validation_checks_native_schema_values_and_rejects_fake_visibility_subfields() {
    let bytes = scene_fixture();
    let cooked = CookedScene::parse(&bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<AnimatedFields>()
        .unwrap();
    let scene = cooked.prepare(&registry).unwrap();
    let appliers = PropertyAppliers::default();
    let owner = entity_id(1);
    assert!(
        validate_prepared_animation(&scene, owner, &marked_clip(vec![translation()]), &appliers)
            .is_ok()
    );
    let unsigned_clip = |end| {
        let mut track = track(
            AnimatedFields::COMPONENT_ID,
            "u16_value",
            [
                (Duration::ZERO, KeyframeValue::I64(2)),
                (STEP * 2, KeyframeValue::I64(end)),
            ],
        );
        track.target_child = Some(entity_id(2));
        marked_clip(vec![track])
    };
    assert!(validate_prepared_animation(&scene, owner, &unsigned_clip(5), &appliers).is_ok());
    assert!(validate_prepared_animation(&scene, owner, &unsigned_clip(65_536), &appliers).is_err());
    let wrong_path = marked_clip(vec![track(
        Visibility::COMPONENT_ID,
        "mode.nonexistent",
        [(Duration::ZERO, KeyframeValue::String("visible".into()))],
    )]);
    assert!(
        matches!(validate_prepared_animation(&scene, owner, &wrong_path, &appliers),
            Err(PropertyAnimationError::WrongValue(path)) if path.to_string() == "mode.nonexistent"
        )
    );
    let typed_clip = |rotation, index: u32| {
        marked_clip(vec![
            constant_3d(Transform3d::COMPONENT_ID, "rotation", rotation),
            constant_3d(
                MorphWeights3d::COMPONENT_ID,
                &format!("weights[{index}]"),
                KeyframeValue::F32(0.75),
            ),
        ])
    };
    let rotation = KeyframeValue::Vec4(Vec4::W);
    assert!(
        validate_prepared_animation(&scene, owner, &typed_clip(rotation.clone(), 1), &appliers)
            .is_ok()
    );
    assert!(
        validate_prepared_animation(&scene, owner, &typed_clip(rotation, 2), &appliers).is_err()
    );
    assert!(
        validate_prepared_animation(
            &scene,
            owner,
            &typed_clip(KeyframeValue::Vec3(Vec3::Z), 1),
            &appliers
        )
        .is_err()
    );
}

#[test]
fn preview_skips_tracks_only_on_rows_where_their_component_was_skipped() {
    use nara_scene::{SceneAsset, SceneSpawnOptions, switch_scene_asset_sync_with_options};

    let bytes = scene_fixture();
    let cooked = CookedScene::parse(&bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    assert!(cooked.prepare(&registry).is_err());
    let prepared = cooked
        .prepare_with_policy(&registry, UnknownComponentPolicy::Skip)
        .unwrap();
    let known = track(
        Transform3d::COMPONENT_ID,
        "translation.x",
        [
            (Duration::ZERO, KeyframeValue::F32(0.0)),
            (STEP * 2, KeyframeValue::F32(8.0)),
        ],
    );
    let mut unknown = track(
        AnimatedFields::COMPONENT_ID,
        "position.x",
        [(Duration::ZERO, KeyframeValue::F32(1.0))],
    );
    let owner = entity_id(1);
    assert!(
        validate_prepared_animation(
            &prepared,
            owner,
            &marked_clip(vec![unknown.clone()]),
            &PropertyAppliers::default()
        )
        .is_err()
    );
    unknown.target_child = Some(entity_id(2));
    let clip = marked_clip(vec![known, unknown]);
    validate_prepared_animation(&prepared, owner, &clip, &PropertyAppliers::default()).unwrap();

    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        AnimationPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let scene = SceneAsset::from_cooked(bytes).unwrap();
    let outcome = switch_scene_asset_sync_with_options(
        world,
        asset_id(1),
        &scene,
        SceneSpawnOptions {
            unknown_components: UnknownComponentPolicy::Skip,
            ..Default::default()
        },
    )
    .unwrap();
    let owner = world
        .resource::<SceneManager>()
        .entities(outcome.instance)
        .unwrap()[&owner];
    let handle = add_asset(world, clip).unwrap();
    world.entity_mut(owner).insert(AnimationPlayer::new(handle));
    app.step_fixed(STEP).unwrap();
    assert!(
        app.world()
            .get::<AnimationPlayer>(owner)
            .unwrap()
            .error()
            .is_none()
    );
    assert_eq!(
        app.world().get::<Transform3d>(owner).unwrap().translation.x,
        4.0
    );
}

#[test]
fn a_despawned_scene_row_is_rejected_before_preparing_its_write() {
    let mut app = app();
    let id = asset_id(1);
    let mut files = MemoryAssetSource::new();
    files.insert(&asset_id_path(id), scene_fixture()).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [(id, NpakEntryKind::Scene)],
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let instance = switch_scene_sync(world, id).unwrap();
    let entities = world.resource::<SceneManager>().entities(instance).unwrap();
    let (owner, child) = (entities[&entity_id(1)], entities[&entity_id(2)]);
    let mut track = track(
        "test.Custom",
        "position",
        [(Duration::ZERO, KeyframeValue::F32(2.0))],
    );
    track.target_child = Some(entity_id(2));
    let clip = add_asset(world, marked_clip(vec![track])).unwrap();
    world.resource_mut::<PropertyAppliers>().register_prepared(
        "test.Custom",
        |_, _, _, _| panic!("a dead scene row must not reach a property preparer"),
        |_, _, _| Ok(true),
    );
    world.entity_mut(owner).insert(AnimationPlayer::new(clip));
    assert!(world.despawn(child));
    app.step_fixed(STEP).unwrap();
    assert!(
        matches!(app.world().get::<AnimationPlayer>(owner).unwrap().error(),
            Some(PropertyAnimationError::MissingTarget(id)) if *id == entity_id(2)
        )
    );
}

#[derive(Component, Schema)]
#[component(immutable, on_discard = shrink_morph_during_commit)]
#[schema(crate = "nara_reflect", id = "test.InterruptingField", version = 1)]
struct InterruptingField {
    value: f32,
    #[schema(skip)]
    morph: Option<Entity>,
}

#[derive(Resource)]
struct InterruptCommit(bool);

#[derive(Component, Schema)]
#[component(immutable, on_discard = remove_animated_fields)]
#[schema(crate = "nara_reflect", id = "test.ADiscardHook", version = 1)]
struct DiscardHook {
    value: f32,
}

fn remove_animated_fields(mut world: DeferredWorld<'_>, hook: HookContext) {
    if world.resource::<InterruptCommit>().0 {
        world
            .commands()
            .entity(hook.entity)
            .remove::<AnimatedFields>();
    }
}

#[test]
fn a_mid_commit_removal_reinserts_the_later_schema_component_with_its_original_fields() {
    let mut app = app();
    app.register_scene_component::<DiscardHook>().unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(InterruptCommit(true));
    let clip = marked_clip(vec![
        constant_3d(DiscardHook::COMPONENT_ID, "value", KeyframeValue::F32(8.0)),
        constant_3d(
            AnimatedFields::COMPONENT_ID,
            "position.x",
            KeyframeValue::F32(10.0),
        ),
        constant_3d(
            AnimatedFields::COMPONENT_ID,
            "position.y",
            KeyframeValue::F32(20.0),
        ),
    ]);
    let handle = add_asset(world, clip).unwrap();
    let entity = world
        .spawn((
            AnimationPlayer::new(handle),
            DiscardHook { value: 2.0 },
            AnimatedFields {
                position: Vec2::new(3.0, 4.0),
                u16_value: Some(42),
                read_only: 7,
                ..Default::default()
            },
        ))
        .id();
    let mut markers = world
        .resource::<Messages<PropertyAnimationEvent>>()
        .get_cursor_current();

    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert_eq!(world.get::<DiscardHook>(entity).unwrap().value, 2.0);
    let fields = world.get::<AnimatedFields>(entity).unwrap();
    assert_eq!(fields.position, Vec2::new(3.0, 4.0));
    assert_eq!(fields.u16_value, Some(42));
    assert_eq!(fields.read_only, 7);
    assert_eq!(
        world.get::<AnimationPlayer>(entity).unwrap().elapsed(),
        Duration::ZERO
    );
    assert_eq!(markers.read(world.resource()).count(), 0);

    app.world_mut().unwrap().resource_mut::<InterruptCommit>().0 = false;
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert_eq!(world.get::<DiscardHook>(entity).unwrap().value, 8.0);
    assert_eq!(
        world.get::<AnimatedFields>(entity).unwrap().position,
        Vec2::new(10.0, 20.0)
    );
    assert_eq!(
        world.get::<AnimationPlayer>(entity).unwrap().elapsed(),
        STEP
    );
    assert_eq!(markers.read(world.resource()).count(), 1);
}

fn shrink_morph_during_commit(mut world: DeferredWorld<'_>, hook: HookContext) {
    if world.resource::<InterruptCommit>().0
        && let Some(morph) = world
            .get::<InterruptingField>(hook.entity)
            .and_then(|field| field.morph)
        && let Some(mut component) = world.get_mut::<MorphWeights3d>(morph)
    {
        component.weights.truncate(1);
    }
}

fn interrupting_targets(
    app: &mut App,
) -> (
    Entity,
    Entity,
    AnimationTargetEntities,
    PropertyAnimationClip,
) {
    app.register_scene_component::<InterruptingField>().unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(InterruptCommit(true));
    let a = world.spawn_empty().id();
    let b = world.spawn_empty().id();
    let (first, second) = (a.min(b), a.max(b));
    world.entity_mut(first).insert((
        Transform3d::IDENTITY,
        InterruptingField {
            value: 2.0,
            morph: Some(second),
        },
    ));
    world.entity_mut(second).insert(MorphWeights3d {
        weights: vec![0.2, 0.4],
    });
    let first_id = entity_id(1);
    let second_id = entity_id(2);
    let targeted = |mut track: PropertyTrack, target| {
        track.target_child = Some(target);
        track
    };
    let clip = marked_clip(vec![
        targeted(
            constant_3d(
                Transform3d::COMPONENT_ID,
                "translation.x",
                KeyframeValue::F32(9.0),
            ),
            first_id,
        ),
        targeted(
            constant_3d(
                InterruptingField::COMPONENT_ID,
                "value",
                KeyframeValue::F32(8.0),
            ),
            first_id,
        ),
        targeted(
            constant_3d(
                MorphWeights3d::COMPONENT_ID,
                "weights[1]",
                KeyframeValue::F32(0.8),
            ),
            second_id,
        ),
    ]);
    let targets = AnimationTargetEntities::new([(first_id, first), (second_id, second)].into());
    (first, second, targets, clip)
}

fn assert_pose_transaction(app: &App, first: Entity, second: Entity, committed: bool) {
    let world = app.world();
    assert_eq!(
        world.get::<Transform3d>(first).unwrap().translation.x,
        if committed { 9.0 } else { 0.0 }
    );
    assert_eq!(
        world.get::<InterruptingField>(first).unwrap().value,
        if committed { 8.0 } else { 2.0 }
    );
    assert_eq!(
        world.get::<MorphWeights3d>(second).unwrap().weights,
        [0.2, if committed { 0.8 } else { 0.4 }]
    );
}

#[test]
fn property_player_rolls_back_a_schema_hook_and_withholds_the_clock_and_markers() {
    let mut app = app();
    let (first, second, targets, clip) = interrupting_targets(&mut app);
    let world = app.world_mut().unwrap();
    let handle = add_asset(world, clip).unwrap();
    let entity = world.spawn((AnimationPlayer::new(handle), targets)).id();
    let mut markers = world
        .resource::<Messages<PropertyAnimationEvent>>()
        .get_cursor_current();

    app.step_fixed(STEP).unwrap();
    assert_pose_transaction(&app, first, second, false);
    assert_eq!(
        app.world()
            .get::<AnimationPlayer>(entity)
            .unwrap()
            .elapsed(),
        Duration::ZERO
    );
    assert_eq!(markers.read(app.world().resource()).count(), 0);

    app.world_mut().unwrap().resource_mut::<InterruptCommit>().0 = false;
    app.step_fixed(STEP).unwrap();
    assert_pose_transaction(&app, first, second, true);
    assert_eq!(
        app.world()
            .get::<AnimationPlayer>(entity)
            .unwrap()
            .elapsed(),
        STEP
    );
    assert_eq!(markers.read(app.world().resource()).count(), 1);
}

#[test]
fn a_mid_commit_hook_leaves_the_graph_on_its_committed_revision_clock_and_events() {
    let mut app = app();
    let (first, second, targets, clip) = interrupting_targets(&mut app);
    let world = app.world_mut().unwrap();
    let before = add_asset(
        world,
        PropertyAnimationClip::new(STEP * 2, PropertyPlaybackMode::Loop, vec![], vec![]).unwrap(),
    )
    .unwrap();
    let after = add_asset(world, clip).unwrap();
    let graph = |clip, name: &str| {
        AnimationGraph::new(
            AnimationNode::StateMachine(StateMachineNode {
                initial: 0,
                aliases: vec![],
                transitions: vec![],
                states: vec![AnimationState {
                    on_enter: vec![format!("enter {name}")],
                    on_exit: vec![format!("exit {name}")],
                    ..AnimationState::new(name, ClipNode::new(clip).into())
                }],
            }),
            [],
        )
        .unwrap()
    };
    let handle = add_asset(world, graph(before, "old")).unwrap();
    let mut player = AnimationGraphPlayer::new(handle);
    player.set_hot_reload_blend_duration(Duration::ZERO);
    let entity = world.spawn((player, targets)).id();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<Assets<AnimationGraph>>()
        .insert(handle, graph(after, "new"));
    let mut markers = world
        .resource::<Messages<AnimationEvent>>()
        .get_cursor_current();
    let mut events = world
        .resource::<Messages<AnimationStateEvent>>()
        .get_cursor_current();

    app.step_fixed(STEP).unwrap();
    assert_pose_transaction(&app, first, second, false);
    let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
    assert!(matches!(
        player.error(),
        Some(AnimationGraphError::PoseCommitInterrupted)
    ));
    assert_eq!(player.current_state(), Some("old"));
    assert_eq!(player.state_elapsed(), Some(STEP));
    assert_eq!(markers.read(app.world().resource()).count(), 0);
    assert_eq!(events.read(app.world().resource()).count(), 0);

    app.world_mut().unwrap().resource_mut::<InterruptCommit>().0 = false;
    app.step_fixed(STEP).unwrap();
    assert_pose_transaction(&app, first, second, true);
    let player = app.world().get::<AnimationGraphPlayer>(entity).unwrap();
    assert_eq!(player.current_state(), Some("new"));
    assert_eq!(player.state_elapsed(), Some(STEP));
    assert!(player.error().is_none());
    assert_eq!(
        markers
            .read(app.world().resource())
            .map(|event| event.marker_name.as_str())
            .collect::<Vec<_>>(),
        ["first"]
    );
    assert_eq!(
        events
            .read(app.world().resource())
            .map(|event| event.name.as_str())
            .collect::<Vec<_>>(),
        ["exit old", "enter new"]
    );
}

#[test]
fn fixed_checkpoint_restores_all_players_and_replays_only_tick_messages() {
    use nara_animation::timeline::{
        SignalMarker, TimelineAsset, TimelinePlayer, TimelinePlugin, TimelineSignalEvent,
        TimelineTrack,
    };
    use nara_app::{FixedBytes, FixedEventLog};
    let mut app = app();
    app.add_plugin(TimelinePlugin).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_asset(world, marked_clip(vec![])).unwrap();
    let graph = add_asset(
        world,
        AnimationGraph::new(ClipNode::new(clip).into(), []).unwrap(),
    )
    .unwrap();
    let timeline = add_asset(
        world,
        TimelineAsset::new(
            0.1,
            vec![TimelineTrack::Signal {
                name: "steps".into(),
                markers: vec![SignalMarker {
                    time_secs: 0.015,
                    name: "step".into(),
                    payload: None,
                }],
            }],
        )
        .unwrap(),
    )
    .unwrap();
    let mut timeline = TimelinePlayer::new(timeline);
    timeline.clock = SimClock::Fixed;
    world.spawn(timeline);
    world.spawn(AnimationGraphPlayer::new(graph));
    world.spawn(AnimationPlayer::new(clip));
    world.spawn(Tween2d::new(STEP * 2, Easing::Linear));
    let bytes = |app: &App| {
        let mut entities = Vec::new();
        app.fixed_checkpoint_entities(&mut entities);
        entities.sort_unstable();
        assert_eq!(entities.len(), 4);
        let mut out = FixedBytes::new(&|e| Some(e.to_bits()));
        app.encode_fixed_checkpoints(&entities, &mut out);
        out.finish()
    };
    app.step_fixed_simulation(STEP).unwrap();
    let before = app.capture_fixed_timeline().unwrap();
    let initial = bytes(&app);
    let mut expected = None;
    for _ in 0..3 {
        app.restore_fixed_timeline(&before).unwrap();
        assert_eq!(bytes(&app), initial);
        app.step_fixed_simulation(STEP).unwrap();
        let state = bytes(&app);
        assert_ne!(initial, state);
        assert_eq!(expected.get_or_insert(state.clone()), &state);
        macro_rules! isolated {
            ($m:ty) => {{
                assert!(app.world().resource::<Messages<$m>>().is_empty());
                assert!(
                    !app.world()
                        .resource::<FixedEventLog<FixedMessage<$m>>>()
                        .at(2)
                        .is_empty()
                );
            }};
        }
        isolated!(AnimationEvent);
        isolated!(PropertyAnimationEvent);
        isolated!(TweenEvent);
        isolated!(TimelineSignalEvent);
    }
}

#[test]
fn restoring_removed_mixed_tweens_only_recreates_fixed_slots() {
    let mut app = app();
    let mut tweens = nara_animation::Tweens::new();
    for (name, clock) in [
        ("host", SimClock::Real),
        ("game", SimClock::Fixed),
        ("frame", SimClock::Virtual),
    ] {
        let mut tween = Tween2d::new(STEP * 4, Easing::Linear);
        tween.clock = clock;
        tweens.set_named_2d(name, tween);
    }
    let owner = app.world_mut().unwrap().spawn(tweens).id();
    let saved = app.capture_fixed_timeline().unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<nara_animation::Tweens>();
    app.restore_fixed_timeline(&saved).unwrap();
    let mut restored = app
        .world_mut()
        .unwrap()
        .get_mut::<nara_animation::Tweens>(owner)
        .unwrap();
    assert!(restored.remove_named("game"));
    assert!(!restored.remove_named("frame"));
    assert!(!restored.remove_named("host"));
}

#[test]
fn restoring_an_identical_pending_nan_seek_preserves_the_player_tick() {
    use nara_animation::timeline::{TimelineAsset, TimelinePlayer, TimelinePlugin};
    use nara_ecs::bevy_ecs::change_detection::DetectChanges;

    let mut app = app();
    app.add_plugin(TimelinePlugin).unwrap();
    let world = app.world_mut().unwrap();
    let timeline = add_asset(world, TimelineAsset::new(1.0, Vec::new()).unwrap()).unwrap();
    let mut player = TimelinePlayer::new(timeline);
    player.clock = SimClock::Fixed;
    player.seek(f64::NAN, true);
    let owner = world.spawn(player).id();
    let tick = |app: &App| {
        app.world()
            .entity(owner)
            .get_ref::<TimelinePlayer>()
            .unwrap()
            .last_changed()
    };
    let saved = app.capture_fixed_timeline().unwrap();
    let before = tick(&app);
    app.world_mut().unwrap().increment_change_tick();
    app.restore_fixed_timeline(&saved).unwrap();
    assert_eq!(tick(&app), before);
}
