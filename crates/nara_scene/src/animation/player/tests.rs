use std::{borrow::Cow, ops::ControlFlow, time::Duration};

use bevy_ecs::{component::Component, world::World};
use nara_app::App;
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{Quat, Vec2, Vec3, Vec4};
use nara_reflect::{
    ComponentCodecError, ComponentRegistryPlugin, ComponentTypeId, ComponentValueError, Schema,
};

use super::{
    AnimationPlayer, AnimationPlugin, KeyframeValue, MarkerBudget, MorphWeights3d,
    PreparedPropertyWrite, PropertyAnimationClip, PropertyAnimationError, PropertyAppliers,
    PropertyMarker, PropertyPlaybackMode, PropertySample, Transform2d, Transform3d,
    read_rest_property, read_transform3d_rest, scan_markers, stage_properties, visit_markers,
};
use crate::{
    RegisterSceneComponent, ScenePlugin,
    animation::{Easing, PropertyKeyframe, PropertyTrack},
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

#[test]
fn indexed_morph_staging_produces_one_commit_per_target_and_rejects_nonfinite_samples() {
    let mut world = World::new();
    let a = world
        .spawn(MorphWeights3d {
            weights: vec![0.0; 256],
        })
        .id();
    let b = world
        .spawn(MorphWeights3d {
            weights: vec![0.0; 256],
        })
        .id();
    let missing = world.spawn_empty().id();
    let component = ComponentTypeId::new(MorphWeights3d::COMPONENT_ID);
    let paths: Vec<_> = (0..256)
        .map(|i| format!("weights[{i}]").parse().unwrap())
        .collect();
    let samples = || {
        paths.iter().flat_map(|path| {
            [a, b].map(|target| PropertySample {
                target,
                component: &component,
                path,
                value: Cow::Owned(KeyframeValue::F32(0.5)),
            })
        })
    };
    let resolve = |_: &World, target| Ok(Some(target));
    let writes = stage_properties(&world, samples(), resolve, |_| false)
        .unwrap()
        .unwrap();
    assert_eq!(writes.len(), 2);
    assert_eq!(world.get::<MorphWeights3d>(a).unwrap().weights, [0.0; 256]);
    for mut write in writes {
        assert!(write.commit(&mut world));
    }
    for entity in [a, b] {
        assert_eq!(
            world.get::<MorphWeights3d>(entity).unwrap().weights,
            [0.5; 256]
        );
    }
    let invalid = |target, value| PropertySample {
        target,
        component: &component,
        path: &paths[0],
        value: Cow::Owned(KeyframeValue::F32(value)),
    };
    assert!(matches!(
        stage_properties(
            &world,
            samples().chain([invalid(b, f32::INFINITY)]),
            resolve,
            |_| false,
        ),
        Err(PropertyAnimationError::Schema(ComponentCodecError::Value(
            ComponentValueError::NonFiniteFloat
        )))
    ));
    assert!(matches!(
        stage_properties(
            &world,
            samples().chain([invalid(missing, 0.0)]),
            resolve,
            |_| false
        ),
        Err(PropertyAnimationError::MissingComponent(
            MorphWeights3d::COMPONENT_ID
        ))
    ));
}

#[derive(Component, Schema)]
#[schema(crate = "nara_reflect", id = "test.RestFields", version = 1)]
struct RestFields {
    channels: Vec4,
    count: u16,
}

#[test]
fn rest_reads_use_authored_kinds_for_native_and_registered_properties() {
    let mut app = app();
    app.add_plugins((ComponentRegistryPlugin, ScenePlugin))
        .unwrap();
    app.register_scene_component::<RestFields>().unwrap();
    let rotation = Quat::from_rotation_z(1.0);
    let transform = Transform3d {
        translation: Vec3::new(3.0, 4.0, 5.0),
        rotation,
        ..Transform3d::IDENTITY
    };
    let channels = Vec4::from(rotation);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            transform,
            MorphWeights3d {
                weights: vec![0.25, 0.75],
            },
            RestFields { channels, count: 7 },
        ))
        .id();
    let read = |component, path: &str, authored| {
        read_rest_property(
            app.world(),
            entity,
            &ComponentTypeId::new(component),
            &path.parse().unwrap(),
            &authored,
        )
        .unwrap()
    };
    assert_eq!(
        read(
            Transform3d::COMPONENT_ID,
            "rotation",
            KeyframeValue::Vec4(Vec4::ZERO)
        ),
        KeyframeValue::Vec4(channels)
    );
    assert_eq!(
        read_transform3d_rest(
            &transform,
            &"translation.y".parse().unwrap(),
            &KeyframeValue::F32(0.0)
        )
        .unwrap(),
        KeyframeValue::F32(4.0)
    );
    assert_eq!(
        read_transform3d_rest(
            &Transform3d {
                rotation: Quat::from_array([0.0; 4]),
                ..transform
            },
            &"rotation".parse().unwrap(),
            &KeyframeValue::Quat(Quat::IDENTITY),
        )
        .unwrap(),
        KeyframeValue::Quat(Quat::IDENTITY)
    );
    assert_eq!(
        read(
            MorphWeights3d::COMPONENT_ID,
            "weights[1]",
            KeyframeValue::F32(0.0)
        ),
        KeyframeValue::F32(0.75)
    );
    assert_eq!(
        read(
            RestFields::COMPONENT_ID,
            "channels",
            KeyframeValue::Vec4(Vec4::ZERO)
        ),
        KeyframeValue::Vec4(channels)
    );
    assert_eq!(
        read(
            RestFields::COMPONENT_ID,
            "channels",
            KeyframeValue::Quat(Quat::IDENTITY)
        ),
        KeyframeValue::Quat(rotation)
    );
    assert_eq!(
        read(RestFields::COMPONENT_ID, "count", KeyframeValue::I64(0)),
        KeyframeValue::I64(7)
    );
}

#[test]
fn marker_scan_budgets_count_rejections_and_emissions_separately_across_calls() {
    let clip = PropertyAnimationClip::new(
        Duration::from_nanos(4),
        PropertyPlaybackMode::Loop,
        vec![],
        [(0, "start"), (1, "middle"), (4, "end")]
            .into_iter()
            .map(|(nanos, name)| PropertyMarker {
                time: Duration::from_nanos(nanos),
                name: name.to_owned(),
            })
            .collect(),
    )
    .unwrap();
    let mut budget = MarkerBudget::new(2, 5);
    let mut offsets = Vec::new();
    scan_markers(
        &clip,
        clip.mode(),
        true,
        Duration::ZERO,
        Duration::from_nanos(1),
        &mut budget,
        |offset, _| {
            offsets.push(offset);
            ControlFlow::Continue(false)
        },
    );
    scan_markers(
        &clip,
        clip.mode(),
        false,
        Duration::from_nanos(1),
        Duration::MAX,
        &mut budget,
        |offset, _| {
            offsets.push(offset);
            ControlFlow::Continue(true)
        },
    );
    assert_eq!(offsets, [0, 1, 4, 4]);

    let mut budget = MarkerBudget::new(usize::MAX, 3);
    offsets.clear();
    scan_markers(
        &clip,
        clip.mode(),
        true,
        Duration::ZERO,
        Duration::MAX,
        &mut budget,
        |offset, _| {
            offsets.push(offset);
            ControlFlow::Continue(false)
        },
    );
    scan_markers(
        &clip,
        clip.mode(),
        false,
        Duration::from_nanos(4),
        Duration::MAX,
        &mut budget,
        |_, _| {
            panic!("the shared scan budget is exhausted");
        },
    );
    assert_eq!(offsets, [0, 1, 4]);

    let mut ordinary = Vec::new();
    visit_markers(
        &clip,
        PropertyPlaybackMode::PingPong,
        true,
        Duration::ZERO,
        Duration::from_nanos(8),
        |offset, marker| {
            ordinary.push((offset, marker.name.clone()));
        },
    );
    assert_eq!(
        ordinary,
        [
            (0, "start".into()),
            (1, "middle".into()),
            (4, "end".into()),
            (7, "middle".into()),
            (8, "start".into())
        ]
    );
    let mut count = 0;
    visit_markers(
        &clip,
        clip.mode(),
        true,
        Duration::ZERO,
        Duration::MAX,
        |_, _| count += 1,
    );
    assert_eq!(count, 1024);
}
