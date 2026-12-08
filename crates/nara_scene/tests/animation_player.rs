#![cfg(feature = "runtime")]

use std::time::Duration;

use nara_app::App;
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{Quat, Vec2, Vec4};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::{
    animation::{
        AnimationPlayer, AnimationPlugin, Easing, KeyframeValue, PreparedPropertyWrite,
        PropertyAnimationClip, PropertyAnimationError, PropertyAppliers, PropertyKeyframe,
        PropertyPlaybackMode, PropertyTrack,
    },
    spatial::{Transform2d, Transform3d},
};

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
        Transform2d::COMPONENT_ID,
        |_, entity, path, value| {
            let KeyframeValue::F32(x) = *value else {
                return Err(PropertyAnimationError::WrongValue(path.clone()));
            };
            Ok(PreparedPropertyWrite::Ready(Box::new(move |world| {
                world.get_mut::<Transform2d>(entity).unwrap().translation.x = x;
            })))
        },
        |_, _, _| Ok(true),
    );
    let movement = |start| {
        clip(vec![track(
            Transform2d::COMPONENT_ID,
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
        .spawn((Transform2d::default(), AnimationPlayer::new(a)))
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
        app.world()
            .get::<Transform2d>(entity)
            .unwrap()
            .translation
            .x,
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
        Transform3d::COMPONENT_ID,
        "rotation",
        KeyframeValue::Quat(value),
    )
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
            Transform2d::COMPONENT_ID,
            "translation",
            KeyframeValue::Vec2(Vec2::new(x, -x)),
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
    let entity = world
        .spawn((Transform2d::default(), Transform3d::default(), player))
        .id();

    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let actual = world.get::<Transform3d>(entity).unwrap().rotation;
    assert!(actual.abs_diff_eq(Quat::from_rotation_y(1.8), 1e-5));
    assert_eq!(
        world.get::<Transform2d>(entity).unwrap().translation,
        Vec2::new(0.125, -0.125),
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
    let actual = app.world().get::<Transform3d>(entity).unwrap().rotation;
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
    let entity = world.spawn((Transform3d::default(), player)).id();

    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<Transform3d>(entity).unwrap().rotation,
        reference,
    );
}
