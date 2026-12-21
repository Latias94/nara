use std::{
    f32::consts::{PI, TAU},
    time::Duration,
};

use nara_animation::{
    AnimationPlayer, AnimationPlugin, Easing, KeyframeValue, PreparedPropertyWrite,
    PropertyAnimationClip, PropertyAnimationError, PropertyAppliers, PropertyKeyframe,
    PropertyPlaybackMode, PropertyTrack,
};
use nara_app::App;
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{Quat, Vec3, Vec4};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::spatial::{EulerRot, RenderOrder2d, Transform};

const STEP: Duration = Duration::from_millis(10);
const LENGTH: Duration = Duration::from_millis(80);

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

fn clip(tracks: Vec<PropertyTrack>) -> PropertyAnimationClip {
    PropertyAnimationClip::new(LENGTH, PropertyPlaybackMode::Once, tracks, vec![]).unwrap()
}

#[test]
fn redirect_before_the_destination_contributes_resumes_the_sole_clip() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    world.resource_mut::<PropertyAppliers>().register_prepared(
        Transform::COMPONENT_ID,
        |_, entity, path, value| {
            let KeyframeValue::F32(x) = *value else {
                return Err(PropertyAnimationError::WrongValue(path.clone()));
            };
            Ok(PreparedPropertyWrite::Ready(Box::new(move |world| {
                world.get_mut::<Transform>(entity).unwrap().translation.x = x;
            })))
        },
        |_, _, _| Ok(true),
    );
    let movement = |start| {
        clip(vec![track(
            Transform::COMPONENT_ID,
            "translation.x",
            vec![
                PropertyKeyframe::new(Duration::ZERO, KeyframeValue::F32(start), Easing::Linear),
                PropertyKeyframe::new(LENGTH, KeyframeValue::F32(start + 8.0), Easing::Linear),
            ],
        )])
    };
    let a = add_asset(world, movement(0.0)).unwrap();
    let b = add_asset(world, movement(10.0)).unwrap();
    let entity = world
        .spawn((Transform::default(), AnimationPlayer::new(a)))
        .id();
    let redirect = |app: &mut App| {
        let mut player = app
            .world_mut()
            .unwrap()
            .get_mut::<AnimationPlayer>(entity)
            .unwrap();
        player.cross_fade_to(b, LENGTH);
        player.cross_fade_to(a, LENGTH);
    };

    app.step_fixed(STEP).unwrap();
    redirect(&mut app);
    app.step_fixed(STEP).unwrap();
    let player = app.world().get::<AnimationPlayer>(entity).unwrap();
    assert!(player.error().is_none());
    assert_eq!(player.elapsed(), STEP * 2);
    assert_eq!(
        app.world().get::<Transform>(entity).unwrap().translation.x,
        2.0
    );

    app.step_fixed(LENGTH).unwrap();
    redirect(&mut app);
    let player = app.world().get::<AnimationPlayer>(entity).unwrap();
    assert_eq!(player.elapsed(), LENGTH);
    assert!(!player.is_playing());
}

fn constant(component: &str, path: &str, value: KeyframeValue) -> PropertyTrack {
    track(
        component,
        path,
        vec![PropertyKeyframe::new(Duration::ZERO, value, Easing::Linear)],
    )
}

fn rotation(value: Quat) -> PropertyTrack {
    constant(
        Transform::COMPONENT_ID,
        "rotation",
        KeyframeValue::Quat(value),
    )
}

#[test]
fn unwrapped_z_tracks_complete_three_turns_and_repeat_in_both_modes() {
    for mode in [PropertyPlaybackMode::Loop, PropertyPlaybackMode::PingPong] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        let angle = track(
            Transform::COMPONENT_ID,
            "rotation_z",
            vec![
                PropertyKeyframe::new(Duration::ZERO, KeyframeValue::F32(0.0), Easing::Linear),
                PropertyKeyframe::new(LENGTH, KeyframeValue::F32(3.0 * TAU), Easing::Linear),
            ],
        );
        let clip = PropertyAnimationClip::new(LENGTH, mode, vec![angle], vec![]).unwrap();
        let handle = add_asset(world, clip).unwrap();
        let entity = world
            .spawn((AnimationPlayer::new(handle), Transform::IDENTITY))
            .id();
        for step in 1..=24 {
            app.step_fixed(STEP).unwrap();
            let phase = if mode == PropertyPlaybackMode::Loop {
                step % 8
            } else {
                8 - (step % 16 - 8_i32).abs()
            };
            let expected = Quat::from_rotation_z(3.0 * TAU * phase as f32 / 8.0);
            let world = app.world();
            assert!(
                world
                    .get::<AnimationPlayer>(entity)
                    .unwrap()
                    .error()
                    .is_none()
            );
            assert!(
                world
                    .get::<Transform>(entity)
                    .unwrap()
                    .rotation
                    .abs_diff_eq(expected, 2e-6)
            );
        }
    }
}

#[test]
fn signed_angles_interpolate_as_authored_across_the_principal_angle_boundary() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let angle = track(
        Transform::COMPONENT_ID,
        "rotation_z",
        vec![
            PropertyKeyframe::new(Duration::ZERO, KeyframeValue::F32(PI - 0.2), Easing::Linear),
            PropertyKeyframe::new(LENGTH, KeyframeValue::F32(PI + 0.2), Easing::Linear),
        ],
    );
    let handle = add_asset(world, clip(vec![angle])).unwrap();
    let entity = world
        .spawn((AnimationPlayer::new(handle), Transform::IDENTITY))
        .id();
    for (step, expected) in [(3, PI - 0.05), (1, PI), (1, PI + 0.05)] {
        app.step_fixed(STEP * step).unwrap();
        let rotation = app.world().get::<Transform>(entity).unwrap().rotation;
        assert!(rotation.abs_diff_eq(Quat::from_rotation_z(expected), 2e-6));
    }
}

#[test]
fn euler_angles_and_painter_fields_commit_their_native_shapes() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let start = Vec3::new(0.2, -0.3, 0.4);
    let end = Vec3::new(2.0 * TAU + 0.7, 1.1, 3.0 * TAU - 0.5);
    let euler = track(
        Transform::COMPONENT_ID,
        "rotation_euler",
        vec![
            PropertyKeyframe::new(Duration::ZERO, KeyframeValue::Vec3(start), Easing::Linear),
            PropertyKeyframe::new(LENGTH, KeyframeValue::Vec3(end), Easing::Linear),
        ],
    );
    let order = RenderOrder2d::COMPONENT_ID;
    let handle = add_asset(
        world,
        clip(vec![
            euler,
            constant(order, "layer", KeyframeValue::I64(-2)),
            constant(order, "sub_order", KeyframeValue::F32(1.25)),
            constant(order, "y_sort_offset", KeyframeValue::F32(0.75)),
            constant(order, "sort_group", KeyframeValue::I64(7)),
        ]),
    )
    .unwrap();
    let entity = world
        .spawn((
            AnimationPlayer::new(handle),
            Transform::IDENTITY,
            RenderOrder2d::default(),
        ))
        .id();
    app.step_fixed(STEP * 3).unwrap();
    let world = app.world();
    assert!(
        world
            .get::<AnimationPlayer>(entity)
            .unwrap()
            .error()
            .is_none()
    );
    let angles = start.lerp(end, 0.375);
    let expected = Quat::from_euler(EulerRot::XYZ, angles.x, angles.y, angles.z);
    assert!(
        world
            .get::<Transform>(entity)
            .unwrap()
            .rotation
            .abs_diff_eq(expected, 2e-6)
    );
    assert_eq!(
        world.get::<RenderOrder2d>(entity).unwrap(),
        &RenderOrder2d {
            layer: -2,
            sub_order: 1.25,
            y_sort_offset: Some(0.75),
            sort_group: Some(7),
        }
    );
}

#[test]
fn competing_rotation_families_reject_the_whole_sample() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let first = add_asset(
        world,
        clip(vec![
            constant(
                Transform::COMPONENT_ID,
                "rotation_z",
                KeyframeValue::F32(1.0),
            ),
            constant(
                Transform::COMPONENT_ID,
                "translation.x",
                KeyframeValue::F32(10.0),
            ),
        ]),
    )
    .unwrap();
    let second = add_asset(
        world,
        clip(vec![constant(
            Transform::COMPONENT_ID,
            "rotation.w",
            KeyframeValue::F32(0.2),
        )]),
    )
    .unwrap();
    let mut player = AnimationPlayer::new(first);
    player.play_weighted([(first, 1.0), (second, 1.0)]).unwrap();
    let initial = Transform::from_xyz(2.0, 3.0, 4.0).with_rotation(Quat::from_rotation_y(0.7));
    let entity = world.spawn((player, initial)).id();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert_eq!(world.get::<Transform>(entity), Some(&initial));
    let player = world.get::<AnimationPlayer>(entity).unwrap();
    assert_eq!(
        player.error(),
        Some(&PropertyAnimationError::CompetingRotationTracks { entity })
    );
    assert_eq!(player.elapsed(), Duration::ZERO);
}

#[test]
fn weighted_fields_use_two_way_slerp_and_a_single_wide_sum_for_more_samples() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let first = Quat::IDENTITY;
    let second = Quat::from_rotation_y(2.4);
    let third = Quat::from_rotation_z(-1.6);
    let translation = |x| {
        constant(
            Transform::COMPONENT_ID,
            "translation",
            KeyframeValue::Vec3(Vec3::new(x, -x, 0.0)),
        )
    };
    let a = add_asset(world, clip(vec![translation(1.0), rotation(first)])).unwrap();
    let b = add_asset(
        world,
        clip(vec![translation(16_777_216.0), rotation(-second)]),
    )
    .unwrap();
    let c = add_asset(world, clip(vec![translation(-12_582_912.0)])).unwrap();
    let d = add_asset(world, clip(vec![rotation(third)])).unwrap();
    let mut player = AnimationPlayer::new(a);
    player
        .play_weighted([(a, 1.0), (b, 3.0), (c, 4.0)])
        .unwrap();
    let entity = world.spawn((Transform::default(), player)).id();

    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let actual = world.get::<Transform>(entity).unwrap().rotation;
    assert!(actual.abs_diff_eq(Quat::from_rotation_y(1.8), 1e-5));
    assert_eq!(
        world.get::<Transform>(entity).unwrap().translation,
        Vec3::new(0.125, -0.125, 0.0),
    );

    app.world_mut()
        .unwrap()
        .get_mut::<AnimationPlayer>(entity)
        .unwrap()
        .play_weighted([(a, 1.0), (b, 3.0), (c, 4.0), (d, 4.0)])
        .unwrap();
    app.step_fixed(STEP).unwrap();
    let to_wide = |rotation: Quat| Vec4::from_array(rotation.to_array()).as_dvec4();
    let expected = (to_wide(first) + 3.0 * to_wide(second) + 4.0 * to_wide(third))
        .normalize()
        .as_vec4();
    let actual = app.world().get::<Transform>(entity).unwrap().rotation;
    assert!(actual.abs_diff_eq(Quat::from_array(expected.to_array()), 1e-6));
    assert!(actual.is_normalized());
}

#[test]
fn cancelled_rotation_sum_keeps_the_first_sample() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let reference = Quat::from_xyzw(0.5, 0.5, 0.5, 0.5);
    let orthogonal = Quat::from_xyzw(0.5, -0.5, 0.5, -0.5);
    let a = add_asset(world, clip(vec![rotation(reference)])).unwrap();
    let b = add_asset(world, clip(vec![rotation(orthogonal)])).unwrap();
    let c = add_asset(world, clip(vec![rotation(-orthogonal)])).unwrap();
    let mut player = AnimationPlayer::new(a);
    // The first weight disappears in the additions, and the orthogonal pair cancels.
    player
        .play_weighted([(a, f32::from_bits(1)), (b, 1.0), (c, 1.0)])
        .unwrap();
    let entity = world.spawn((Transform::default(), player)).id();

    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<Transform>(entity).unwrap().rotation,
        reference,
    );
}
