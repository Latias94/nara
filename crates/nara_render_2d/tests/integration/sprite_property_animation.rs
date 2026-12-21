use std::time::Duration;

use nara_animation::{
    AnimationPlugin, Easing, KeyframeValue, PropertyAnimationClip, PropertyKeyframe,
    PropertyPlaybackMode, PropertyTrack, SPRITE_COMPONENT_ID,
    graph::{
        AddLayerNode, AnimParam, AnimParameter, AnimationGraph, AnimationGraphPlayer,
        AnimationNode, ClipNode, LayerMode, LayerWeight,
    },
};
use nara_app::App;
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{Color, Vec2};
use nara_ecs::World;
use nara_reflect::{ComponentTypeId, Schema};
use nara_render_2d::sprite::{Sprite, SpritePropertyAnimationPlugin};
use nara_scene::{components::SpriteSource, spatial::RenderOrder2d};

const CLIP_DURATION: Duration = Duration::from_millis(100);

fn track(component: &str, path: &str, from: KeyframeValue, to: KeyframeValue) -> PropertyTrack {
    PropertyTrack::new(
        None,
        ComponentTypeId::new(component),
        path.parse().unwrap(),
        vec![
            PropertyKeyframe::new(Duration::ZERO, from, Easing::Linear),
            PropertyKeyframe::new(CLIP_DURATION, to, Easing::Linear),
        ],
    )
    .unwrap()
}

fn clip(world: &mut World, tracks: Vec<PropertyTrack>) -> AnimationNode {
    let clip =
        PropertyAnimationClip::new(CLIP_DURATION, PropertyPlaybackMode::Once, tracks, vec![])
            .unwrap();
    ClipNode::new(add_asset(world, clip).unwrap()).into()
}

#[test]
fn sprite_clip_and_override_layer_apply_and_restore_every_runtime_field() {
    use nara_animation::AnimationPlayer;
    use nara_core::Vec4;
    use nara_render_2d::sprite::{SpriteAnchor, TextureRegion};

    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin, SpritePropertyAnimationPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let region = TextureRegion::new(Vec2::new(0.25, 0.5), Vec2::splat(0.25));
    let tracks = [
        ("flip_x", KeyframeValue::Bool(true)),
        ("flip_y", KeyframeValue::Bool(false)),
        ("layer", KeyframeValue::I64(-5)),
        ("sort_key", KeyframeValue::I64(19)),
        ("anchor", KeyframeValue::Vec2(Vec2::splat(0.5))),
        (
            "texture_region",
            KeyframeValue::Vec4(Vec4::new(0.25, 0.5, 0.25, 0.25)),
        ),
    ]
    .into_iter()
    .map(|(name, value)| track(SPRITE_COMPONENT_ID, name, value.clone(), value))
    .collect();
    let animation =
        PropertyAnimationClip::new(CLIP_DURATION, PropertyPlaybackMode::Once, tracks, vec![])
            .unwrap();
    let handle = add_asset(world, animation).unwrap();
    let rest = Sprite {
        flip_y: true,
        layer: 4,
        sort_key: -3,
        anchor: SpriteAnchor::BOTTOM_LEFT,
        ..Default::default()
    };
    let animated = Sprite {
        flip_x: true,
        flip_y: false,
        layer: -5,
        sort_key: 19,
        anchor: SpriteAnchor::TOP_RIGHT,
        texture_region: Some(region),
        ..rest.clone()
    };
    let direct = world
        .spawn((rest.clone(), AnimationPlayer::new(handle)))
        .id();
    let base = clip(
        world,
        vec![track(
            RenderOrder2d::COMPONENT_ID,
            "sub_order",
            KeyframeValue::F32(0.0),
            KeyframeValue::F32(1.0),
        )],
    );
    let graph = AnimationGraph::new(
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(ClipNode::new(handle).into()),
            mask: None,
            mode: LayerMode::Override,
            weight: LayerWeight::Parameter("weight".into()),
        }),
        [AnimParameter::new("weight", AnimParam::Float(1.0))],
    )
    .unwrap();
    let graph = add_asset(world, graph).unwrap();
    let original = [rest.clone(), rest.with_texture_region(TextureRegion::FULL)];
    let layered = original.each_ref().map(|sprite| {
        world
            .spawn((
                sprite.clone(),
                RenderOrder2d::default(),
                AnimationGraphPlayer::new(graph),
            ))
            .id()
    });
    app.step_fixed(CLIP_DURATION).unwrap();
    assert_eq!(app.world().get::<Sprite>(direct), Some(&animated));
    for entity in layered {
        assert_eq!(app.world().get::<Sprite>(entity), Some(&animated));
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationGraphPlayer>(entity)
            .unwrap()
            .set_parameter("weight", AnimParam::Float(0.0))
            .unwrap();
    }
    app.step_fixed(CLIP_DURATION).unwrap();
    for (entity, sprite) in layered.into_iter().zip(original) {
        assert_eq!(app.world().get::<Sprite>(entity), Some(&sprite));
    }
}

#[test]
fn sprite_layers_blend_from_the_live_rest_pose_and_restore_it() {
    use KeyframeValue::{Color as Tint, F32, Vec2 as Size};

    let rest_size = Vec2::new(24.0, 16.0);
    let rest_tint = Color::rgba(0.25, 0.5, 0.75, 0.5);
    for (mode, size, tint) in [
        (
            LayerMode::Override,
            Vec2::new(36.0, 28.0),
            Color::rgba(0.625, 0.625, 0.75, 0.75),
        ),
        (
            LayerMode::Additive,
            Vec2::new(32.0, 24.0),
            Color::rgba(0.5, 0.75, 0.875, 0.625),
        ),
    ] {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, AnimationPlugin, SpritePropertyAnimationPlugin))
            .unwrap();
        let world = app.world_mut().unwrap();
        let base = clip(
            world,
            vec![track(
                RenderOrder2d::COMPONENT_ID,
                "sub_order",
                F32(0.0),
                F32(3.0),
            )],
        );
        let layer = clip(
            world,
            vec![
                track(
                    SPRITE_COMPONENT_ID,
                    "size",
                    Size(Vec2::new(32.0, 24.0)),
                    Size(Vec2::new(48.0, 40.0)),
                ),
                track(
                    SPRITE_COMPONENT_ID,
                    "tint",
                    Tint(Color::rgba(0.5, 0.25, 0.5, 0.75)),
                    Tint(Color::rgba(1.0, 0.75, 0.75, 1.0)),
                ),
            ],
        );
        let graph = AnimationGraph::new(
            AnimationNode::AddLayer(AddLayerNode {
                base: Box::new(base),
                layer: Box::new(layer),
                mask: None,
                mode,
                weight: LayerWeight::Parameter("highlight".into()),
            }),
            [AnimParameter::new("highlight", AnimParam::Float(0.0))],
        )
        .unwrap();
        let graph = add_asset(world, graph).unwrap();
        let entity = world
            .spawn((
                Sprite::from_color(rest_size, rest_tint),
                RenderOrder2d::default(),
                AnimationGraphPlayer::new(graph),
            ))
            .id();

        let check_pose = |app: &App, size, tint| {
            let world = app.world();
            let player = world.get::<AnimationGraphPlayer>(entity).unwrap();
            assert!(player.error().is_none(), "{mode:?}: {:?}", player.error());
            let sprite = world.get::<Sprite>(entity).unwrap();
            assert_eq!(sprite.size, size, "{mode:?}");
            assert_eq!(sprite.material.tint, tint, "{mode:?}");
            assert_eq!(world.get::<RenderOrder2d>(entity).unwrap().sub_order, 3.0);
        };

        app.step_fixed(CLIP_DURATION).unwrap();
        check_pose(&app, rest_size, rest_tint);
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationGraphPlayer>(entity)
            .unwrap()
            .set_parameter("highlight", AnimParam::Float(0.5))
            .unwrap();
        for _ in 0..2 {
            app.step_fixed(CLIP_DURATION).unwrap();
            check_pose(&app, size, tint);
        }
        app.world_mut()
            .unwrap()
            .get_mut::<AnimationGraphPlayer>(entity)
            .unwrap()
            .clear_parameter("highlight");
        app.step_fixed(CLIP_DURATION).unwrap();
        check_pose(&app, rest_size, rest_tint);
    }
}

#[test]
fn an_inactive_sprite_layer_restores_after_hydration_without_blocking_the_base() {
    use KeyframeValue::{F32, Vec2 as Size};

    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin, SpritePropertyAnimationPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let base = clip(
        world,
        vec![track(
            RenderOrder2d::COMPONENT_ID,
            "sub_order",
            F32(0.0),
            F32(10.0),
        )],
    );
    let layer = clip(
        world,
        vec![track(
            SPRITE_COMPONENT_ID,
            "size",
            Size(Vec2::splat(10.0)),
            Size(Vec2::splat(10.0)),
        )],
    );
    let graph = AnimationGraph::new(
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(base),
            layer: Box::new(layer),
            mask: None,
            mode: LayerMode::Override,
            weight: LayerWeight::Parameter("layer".into()),
        }),
        [AnimParameter::new("layer", AnimParam::Float(0.5))],
    )
    .unwrap();
    let graph = add_asset(world, graph).unwrap();
    let entity = world
        .spawn((
            Sprite::from_color(Vec2::splat(2.0), Color::WHITE),
            SpriteSource::default(),
            RenderOrder2d::default(),
            AnimationGraphPlayer::new(graph),
        ))
        .id();
    app.step_fixed(Duration::from_millis(25)).unwrap();
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().size,
        Vec2::splat(6.0)
    );
    let world = app.world_mut().unwrap();
    world.entity_mut(entity).remove::<Sprite>();
    world
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .set_parameter("layer", AnimParam::Float(0.0))
        .unwrap();

    app.step_fixed(Duration::from_millis(25)).unwrap();
    assert_eq!(
        app.world().get::<RenderOrder2d>(entity).unwrap().sub_order,
        5.0
    );
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(Sprite::from_color(Vec2::splat(6.0), Color::WHITE));
    app.step_fixed(Duration::from_millis(25)).unwrap();
    assert_eq!(
        app.world().get::<RenderOrder2d>(entity).unwrap().sub_order,
        7.5
    );
    assert_eq!(
        app.world().get::<Sprite>(entity).unwrap().size,
        Vec2::splat(2.0)
    );
}
