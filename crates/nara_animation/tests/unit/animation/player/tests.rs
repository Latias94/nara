use std::{borrow::Cow, ops::ControlFlow, time::Duration};

use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{Quat, Vec3, Vec4};
use nara_ecs::{Component, World};
use nara_reflect::{
    ComponentCodecError, ComponentRegistryPlugin, ComponentTypeId, ComponentValueError, Schema,
};

use super::{
    AnimationPlugin, KeyframeValue, MarkerBudget, MarkerTracks, PropertyAnimationClip,
    PropertyAnimationError, PropertyMarker, PropertyPlaybackMode, PropertySample,
    commit_properties, read_rest_property, read_transform3d_rest, scan_markers, stage_properties,
    visit_markers,
};
use nara_scene::{
    RegisterSceneComponent, ScenePlugin,
    spatial::{MorphWeights3d, Transform3d},
};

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
    assert!(commit_properties(&mut world, writes, false, |_| true).unwrap());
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
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        AnimationPlugin,
        ComponentRegistryPlugin,
        ScenePlugin,
    ))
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
        MarkerTracks {
            clip: &clip,
            overlay: &[],
        },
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
        MarkerTracks {
            clip: &clip,
            overlay: &[],
        },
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
        MarkerTracks {
            clip: &clip,
            overlay: &[],
        },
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
        MarkerTracks {
            clip: &clip,
            overlay: &[],
        },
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
