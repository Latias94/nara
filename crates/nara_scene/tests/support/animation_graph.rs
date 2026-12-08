#![allow(dead_code)] // Each test target uses a different subset of these fixtures.

use std::time::Duration;

use bevy_ecs::{entity::Entity, world::World};
use nara_app::App;
use nara_asset::{AssetPlugin, Handle, add_asset};
use nara_core::{EntityUuid, Quat, Vec3};
use nara_reflect::{ComponentTypeId, Schema};
use nara_scene::{
    animation::{
        AnimationPlugin, Easing, KeyframeValue as Value, PropertyAnimationClip, PropertyKeyframe,
        PropertyMarker,
        PropertyPlaybackMode::{self, Once},
        PropertyTrack,
        graph::{
            AnimParam, AnimParameter, AnimationGraph, AnimationGraphPlayer, AnimationNode, ClipNode,
        },
    },
    spatial::Transform3d,
};

pub(crate) fn app() -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin)).unwrap();
    app
}

pub(crate) fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

pub(crate) fn track<C: Schema>(
    target: Option<EntityUuid>,
    path: &str,
    keys: impl IntoIterator<Item = (u64, Value)>,
) -> PropertyTrack {
    PropertyTrack::new(
        target,
        ComponentTypeId::new(C::COMPONENT_ID),
        path.parse().unwrap(),
        keys.into_iter()
            .map(|(time, value)| PropertyKeyframe::new(ms(time), value, Easing::Linear))
            .collect(),
    )
    .unwrap()
}

pub(crate) fn translation(
    target: Option<EntityUuid>,
    keys: impl IntoIterator<Item = (u64, Vec3)>,
) -> PropertyTrack {
    track::<Transform3d>(
        target,
        "translation",
        keys.into_iter()
            .map(|(time, value)| (time, Value::Vec3(value))),
    )
}

pub(crate) fn rotation(
    target: Option<EntityUuid>,
    keys: impl IntoIterator<Item = (u64, Quat)>,
) -> PropertyTrack {
    track::<Transform3d>(
        target,
        "rotation",
        keys.into_iter()
            .map(|(time, value)| (time, Value::Quat(value))),
    )
}

pub(crate) fn clip(
    length: u64,
    mode: PropertyPlaybackMode,
    tracks: impl IntoIterator<Item = PropertyTrack>,
    markers: &[(u64, &str)],
) -> PropertyAnimationClip {
    PropertyAnimationClip::new(
        ms(length),
        mode,
        tracks.into_iter().collect(),
        markers
            .iter()
            .map(|&(time, name)| PropertyMarker {
                time: ms(time),
                name: name.into(),
            })
            .collect(),
    )
    .unwrap()
}

pub(crate) fn once(
    world: &mut World,
    length: u64,
    tracks: impl IntoIterator<Item = PropertyTrack>,
) -> AnimationNode {
    let clip = clip(length, Once, tracks, &[]);
    ClipNode::new(add_asset(world, clip).unwrap()).into()
}

pub(crate) fn graph(
    world: &mut World,
    root: AnimationNode,
    parameters: impl IntoIterator<Item = AnimParameter>,
) -> Handle<AnimationGraph> {
    add_asset(world, AnimationGraph::new(root, parameters).unwrap()).unwrap()
}

pub(crate) fn player(app: &App, entity: Entity) -> &AnimationGraphPlayer {
    app.world().get::<AnimationGraphPlayer>(entity).unwrap()
}

pub(crate) fn set_parameter(app: &mut App, entity: Entity, name: &str, value: AnimParam) {
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .set_parameter(name, value)
        .unwrap();
}

pub(crate) fn pose(app: &App, entity: Entity) -> Transform3d {
    *app.world().get::<Transform3d>(entity).unwrap()
}
