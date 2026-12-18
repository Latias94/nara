use std::time::Duration;

use nara_animation::{
    AnimationPlayer, AnimationPlugin, Easing, KeyframeValue, PropertyAnimationClip,
    PropertyAnimationError, PropertyAnimationEvent, PropertyKeyframe, PropertyMarker,
    PropertyPlaybackMode, PropertyTrack,
};
use nara_app::App;
use nara_asset::{AssetPlugin, Assets, add_asset, allocate_anonymous_handle};
use nara_core::{Quat, Vec2};
use nara_ecs::Messages;
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::spatial::{Transform2d, Transform3d, Visibility};

const STEP: Duration = Duration::from_millis(10);
const CLIP_LENGTH: Duration = Duration::from_millis(80);

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin)).unwrap();
    app
}

fn track(component: &str, path: &str, keys: Vec<PropertyKeyframe>) -> PropertyTrack {
    PropertyTrack::new(
        None,
        ComponentTypeId::new(component),
        path.parse().unwrap(),
        keys,
    )
    .unwrap()
}

fn constant(component: &str, path: &str, value: KeyframeValue) -> PropertyTrack {
    track(
        component,
        path,
        vec![PropertyKeyframe::new(Duration::ZERO, value, Easing::Linear)],
    )
}

fn clip(tracks: Vec<PropertyTrack>) -> PropertyAnimationClip {
    PropertyAnimationClip::new(CLIP_LENGTH, PropertyPlaybackMode::Once, tracks, vec![]).unwrap()
}

fn translation_clip(start: f32) -> PropertyAnimationClip {
    clip(vec![track(
        Transform2d::COMPONENT_ID,
        "translation.x",
        vec![
            PropertyKeyframe::new(Duration::ZERO, KeyframeValue::F32(start), Easing::Linear),
            PropertyKeyframe::new(CLIP_LENGTH, KeyframeValue::F32(start + 8.0), Easing::Linear),
        ],
    )])
}

#[test]
fn weighted_clips_normalize_per_path_and_blend_rotations_on_the_shortest_arc() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let pose = |x, rotation, visibility: &str| {
        clip(vec![
            constant(
                Transform2d::COMPONENT_ID,
                "translation",
                KeyframeValue::Vec2(Vec2::splat(x)),
            ),
            constant(Transform2d::COMPONENT_ID, "scale.x", KeyframeValue::F32(x)),
            constant(
                Transform3d::COMPONENT_ID,
                "rotation",
                KeyframeValue::Quat(rotation),
            ),
            constant(
                Visibility::COMPONENT_ID,
                "mode",
                KeyframeValue::String(visibility.into()),
            ),
        ])
    };
    let a = add_asset(world, pose(2.0, Quat::IDENTITY, "visible")).unwrap();
    let b = add_asset(world, pose(6.0, -Quat::from_rotation_y(2.0), "hidden")).unwrap();
    let c = add_asset(
        world,
        clip(vec![
            constant(
                Transform2d::COMPONENT_ID,
                "translation.x",
                KeyframeValue::F32(9.0),
            ),
            constant(
                Transform2d::COMPONENT_ID,
                "scale.x",
                KeyframeValue::F32(8.0),
            ),
            constant(Transform2d::COMPONENT_ID, "z", KeyframeValue::F32(7.0)),
        ]),
    )
    .unwrap();
    let ignored = allocate_anonymous_handle().unwrap();
    let mut player = AnimationPlayer::new(a);
    player
        .play_weighted([(a, 2.0), (b, 2.0), (c, 4.0), (ignored, 0.0)])
        .unwrap();
    let entity = world
        .spawn((
            Transform2d::default(),
            Transform3d::default(),
            Visibility::Inherited,
            player,
        ))
        .id();

    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let transform = world.get::<Transform2d>(entity).unwrap();
    assert_eq!(transform.translation, Vec2::new(9.0, 4.0));
    assert_eq!(transform.scale, Vec2::new(6.0, 1.0));
    assert_eq!(transform.z, 7.0);
    let rotation = world.get::<Transform3d>(entity).unwrap().rotation;
    assert!(rotation.dot(Quat::from_rotation_y(1.0)).abs() > 0.999_999);
    assert_eq!(world.get::<Visibility>(entity), Some(&Visibility::Visible));

    app.world_mut()
        .unwrap()
        .get_mut::<AnimationPlayer>(entity)
        .unwrap()
        .play_weighted([(a, 0.0), (b, 1.0), (c, 0.0)])
        .unwrap();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert_eq!(
        world.get::<Transform2d>(entity).unwrap().translation,
        Vec2::splat(6.0)
    );
    assert_eq!(world.get::<Visibility>(entity), Some(&Visibility::Hidden));
    let rotation = world.get::<Transform3d>(entity).unwrap().rotation;
    assert!(rotation.dot(Quat::from_rotation_y(2.0)).abs() > 0.999_999);
}

#[test]
fn cross_fade_waits_for_assets_and_uses_the_reloaded_destination_at_its_current_time() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let a = add_asset(world, translation_clip(0.0)).unwrap();
    let b = allocate_anonymous_handle().unwrap();
    let entity = world
        .spawn((Transform2d::default(), AnimationPlayer::new(a)))
        .id();
    let x = |app: &App| {
        app.world()
            .get::<Transform2d>(entity)
            .unwrap()
            .translation
            .x
    };
    let elapsed = |app: &App| {
        app.world()
            .get::<AnimationPlayer>(entity)
            .unwrap()
            .elapsed()
    };
    app.step_fixed(STEP).unwrap();
    assert_eq!(x(&app), 1.0);

    let world = app.world_mut().unwrap();
    world
        .get_mut::<AnimationPlayer>(entity)
        .unwrap()
        .cross_fade_to(b, STEP * 2);
    assert_eq!(x(&app), 1.0);
    app.step_fixed(STEP).unwrap();
    assert_eq!(x(&app), 1.0);
    assert_eq!(elapsed(&app), Duration::ZERO);

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<PropertyAnimationClip>>()
        .insert(b, translation_clip(10.0));
    app.step_fixed(STEP).unwrap();
    assert_eq!(x(&app), 6.5);
    assert_eq!(elapsed(&app), STEP);

    let world = app.world_mut().unwrap();
    world.get_mut::<AnimationPlayer>(entity).unwrap().pause();
    let mut assets = world.resource_mut::<Assets<PropertyAnimationClip>>();
    assets.remove(a);
    assets.insert(b, translation_clip(20.0));
    app.step_fixed(STEP).unwrap();
    assert_eq!(x(&app), 6.5);
    assert_eq!(elapsed(&app), STEP);

    app.world_mut()
        .unwrap()
        .get_mut::<AnimationPlayer>(entity)
        .unwrap()
        .resume();
    app.step_fixed(STEP).unwrap();
    assert_eq!(x(&app), 22.0);
    assert_eq!(elapsed(&app), STEP * 2);
    app.step_fixed(STEP).unwrap();
    assert_eq!(x(&app), 23.0);
}

#[test]
fn cross_fade_markers_use_the_weight_at_each_crossing() {
    let run = |steps: &[u32]| {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let source = PropertyAnimationClip::new(
            STEP * 20,
            PropertyPlaybackMode::Once,
            vec![constant(
                Transform2d::COMPONENT_ID,
                "translation.y",
                KeyframeValue::F32(1.0),
            )],
            [50, 100, 110]
                .map(|ms| PropertyMarker {
                    time: Duration::from_millis(ms),
                    name: format!("{ms}ms"),
                })
                .into(),
        )
        .unwrap();
        let a = add_asset(world, source).unwrap();
        let b = add_asset(world, translation_clip(10.0)).unwrap();
        let mut player = AnimationPlayer::new(a);
        player.cross_fade_to(b, STEP * 10);
        world.spawn((Transform2d::default(), player));
        let mut events = world
            .resource::<Messages<PropertyAnimationEvent>>()
            .get_cursor_current();
        let mut names = Vec::new();
        for &step in steps {
            app.step_fixed(STEP * step).unwrap();
            for event in events.read(app.world().resource()) {
                if let PropertyAnimationEvent::Marker { name, .. } = event {
                    names.push(name.to_string());
                }
            }
        }
        names
    };
    assert_eq!(run(&[5, 5]), ["50ms"]);
    assert_eq!(run(&[10]), ["50ms"]);
    assert_eq!(run(&[12]), ["50ms"]);
    assert_eq!(run(&[3, 9]), ["50ms"]);
}

#[test]
fn redirecting_a_fade_keeps_applied_weights_and_active_clip_times() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let a = add_asset(world, translation_clip(0.0)).unwrap();
    let b = add_asset(world, translation_clip(10.0)).unwrap();
    let entity = world
        .spawn((Transform2d::default(), AnimationPlayer::new(a)))
        .id();
    app.step_fixed(STEP).unwrap();

    for (clip, duration, expected) in [
        (b, STEP * 2, &[6.5][..]),
        (a, STEP * 2, &[5.25, 4.0][..]),
        (a, Duration::ZERO, &[1.0, 2.0][..]),
    ] {
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationPlayer>(entity)
            .unwrap()
            .cross_fade_to(clip, duration);
        for &x in expected {
            app.step_fixed(STEP).unwrap();
            let transform = app.world().get::<Transform2d>(entity).unwrap();
            assert_eq!(transform.translation.x, x);
        }
    }
}

#[test]
fn a_failed_blended_sample_preserves_fields_time_and_events() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let a = add_asset(world, translation_clip(0.0)).unwrap();
    let b = add_asset(
        world,
        PropertyAnimationClip::new(
            CLIP_LENGTH,
            PropertyPlaybackMode::Once,
            vec![
                constant(
                    Transform2d::COMPONENT_ID,
                    "translation.x",
                    KeyframeValue::F32(10.0),
                ),
                constant(
                    Visibility::COMPONENT_ID,
                    "mode",
                    KeyframeValue::String("malformed".into()),
                ),
            ],
            vec![PropertyMarker {
                time: STEP,
                name: "step".into(),
            }],
        )
        .unwrap(),
    )
    .unwrap();
    let mut player = AnimationPlayer::new(a);
    player.play_weighted([(a, 1.0), (b, 1.0)]).unwrap();
    let entity = world
        .spawn((Transform2d::default(), Visibility::Inherited, player))
        .id();
    let ticks = world
        .entity(entity)
        .get_change_ticks::<Transform2d>()
        .unwrap()
        .changed;
    let mut events = world
        .resource::<Messages<PropertyAnimationEvent>>()
        .get_cursor_current();

    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let player = world.get::<AnimationPlayer>(entity).unwrap();
    assert!(
        matches!(player.error(), Some(PropertyAnimationError::WrongValue(path)) if path.to_string() == "mode")
    );
    assert!(!player.is_playing());
    assert_eq!(player.elapsed(), Duration::ZERO);
    assert_eq!(world.get::<Transform2d>(entity).unwrap().translation.x, 0.0);
    assert_eq!(
        world
            .entity(entity)
            .get_change_ticks::<Transform2d>()
            .unwrap()
            .changed,
        ticks
    );
    assert_eq!(events.read(world.resource()).count(), 0);
}
