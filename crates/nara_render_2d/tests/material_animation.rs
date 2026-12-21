#![cfg(feature = "sprite-source-hydration")]

use nara_animation::{
    AnimationPlayer, AnimationPlugin, Easing, KeyframeValue, MATERIAL_ANIMATION_COMPONENT_ID,
    PropertyAnimationClip, PropertyAnimationError, PropertyKeyframe, PropertyPlaybackMode,
    PropertyTrack, Tween2d, TweenPlugin, material_parameter_path,
};
use nara_app::{App, FixedBytes};
use nara_asset::{AssetPlugin, add_asset, allocate_anonymous_handle};
use nara_core::{Color, Vec2};
use nara_reflect::ComponentTypeId;
use nara_render_2d::{
    material::{
        Material2dBinding,
        combat_fx::{FlashWhite, flash_white},
    },
    mesh2d::{Mesh2d, Mesh2dMaterial, Mesh2dMaterialExtension, WebGpuFallbackPolicy},
    sprite::{Sprite, SpritePropertyAnimationPlugin},
};
use nara_render_data::{
    MaterialAnimationTarget as Target, MaterialParameterOverrides as Overrides,
    MaterialParameterValue as Value,
};
use std::time::Duration;

#[path = "material_animation/lifecycle.rs"]
mod lifecycle;

const STEP: Duration = Duration::from_millis(25);

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        AnimationPlugin,
        TweenPlugin,
        SpritePropertyAnimationPlugin,
    ))
    .unwrap();
    app
}

fn flash(amount: f32) -> Material2dBinding {
    flash_white(FlashWhite {
        flash_color: Color::WHITE,
        flash_amount: amount,
    })
    .unwrap()
}

fn bytes(app: &App) -> Vec<u8> {
    let mut entities = Vec::new();
    app.fixed_checkpoint_entities(&mut entities);
    entities.sort_unstable();
    entities.dedup();
    let mut out = FixedBytes::new(&|e| Some(e.to_bits()));
    app.encode_fixed_checkpoints(&entities, &mut out);
    out.finish()
}

#[test]
fn material_tweens_isolate_sprite_and_mesh_bindings_across_cancel_reload_and_rollback() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let binding = flash(0.125);
    let tween = Tween2d::new(STEP * 4, Easing::Linear)
        .with_material_base_color(Color::BLACK, Color::WHITE)
        .with_material_parameter("flash_amount", 1.0_f32, 0.0_f32);
    let sprite = world
        .spawn((Sprite::default(), binding.clone(), tween.clone()))
        .id();
    let sibling = world.spawn((Sprite::default(), binding.clone())).id();
    let material = Mesh2dMaterial::new(
        binding.clone(),
        Mesh2dMaterialExtension::Fragment,
        WebGpuFallbackPolicy::Stock,
    )
    .unwrap();
    let mesh = Mesh2d::new(allocate_anonymous_handle().unwrap());
    let mesh_sibling = world.spawn((mesh.clone(), material.clone())).id();
    let mesh = world.spawn((mesh, material, tween)).id();
    app.step_fixed_simulation(STEP).unwrap();
    let saved = app.capture_fixed_timeline().unwrap();
    let before = bytes(&app);
    let mut expected = None;
    for _ in 0..2 {
        app.restore_fixed_timeline(&saved).unwrap();
        assert_eq!(bytes(&app), before);
        app.step_fixed_simulation(STEP).unwrap();
        let after = bytes(&app);
        assert_ne!(before, after);
        assert_eq!(expected.get_or_insert(after.clone()), &after);
    }
    let world = app.world_mut().unwrap();
    for entity in [sprite, mesh] {
        let overrides = world.get::<Overrides>(entity).unwrap();
        assert_eq!(
            overrides.base_color(),
            Some(Color::rgba(0.5, 0.5, 0.5, 1.0))
        );
        let source = world
            .get::<Material2dBinding>(entity)
            .or_else(|| {
                world
                    .get::<Mesh2dMaterial>(entity)
                    .map(Mesh2dMaterial::binding)
            })
            .unwrap();
        assert_eq!(source.with_overrides(overrides), flash(0.5));
        assert_eq!(source, &binding);
        world.get_mut::<Tween2d>(entity).unwrap().cancel();
    }
    for entity in [sibling, mesh_sibling] {
        assert!(world.get::<Overrides>(entity).is_none());
    }
    world.entity_mut(sprite).insert(flash(0.375));
    assert_eq!(
        world
            .get::<Material2dBinding>(sprite)
            .unwrap()
            .with_overrides(world.get::<Overrides>(sprite).unwrap()),
        flash(0.5)
    );
    app.step_fixed_simulation(STEP).unwrap();
    for entity in [sprite, mesh] {
        assert!(app.world().get::<Overrides>(entity).is_none());
    }
    assert_eq!(
        app.world().get::<Material2dBinding>(sprite),
        Some(&flash(0.375))
    );
}

#[test]
fn material_clip_stop_restores_existing_override_and_releases_tint() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let target = Target::ShaderParameter("flash_amount".into());
    let mut rest = Overrides::default();
    rest.set(target.clone(), Value::F32(0.375)).unwrap();
    let tracks = [
        (target.field_path(), KeyframeValue::F32(1.0)),
        ("tint".parse().unwrap(), KeyframeValue::Color(Color::BLACK)),
    ]
    .into_iter()
    .map(|(path, value)| {
        PropertyTrack::new(
            None,
            ComponentTypeId::new(MATERIAL_ANIMATION_COMPONENT_ID),
            path,
            vec![PropertyKeyframe::new(Duration::ZERO, value, Easing::Linear)],
        )
        .unwrap()
    })
    .collect();
    let clip =
        PropertyAnimationClip::new(STEP * 4, PropertyPlaybackMode::Once, tracks, vec![]).unwrap();
    let handle = add_asset(world, clip).unwrap();
    let entity = world
        .spawn((
            Sprite::default(),
            flash(0.125),
            rest.clone(),
            AnimationPlayer::new(handle),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let fields = app.world().get::<Overrides>(entity).unwrap();
    assert_eq!(fields.get(&target), Some(Value::F32(1.0)));
    assert_eq!(fields.base_color(), Some(Color::BLACK));
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationPlayer>(entity)
        .unwrap()
        .stop();
    app.step_fixed(STEP).unwrap();
    assert_eq!(app.world().get::<Overrides>(entity), Some(&rest));
}

#[test]
fn material_timeline_releases_its_property_on_stop() {
    use nara_animation::timeline::{
        TimelineAsset, TimelineKeyframe, TimelinePlayer, TimelinePlugin, TimelineTarget,
        TimelineTrack,
    };
    let mut app = app();
    app.add_plugin(TimelinePlugin).unwrap();
    let world = app.world_mut().unwrap();
    let timeline = TimelineAsset::new(
        1.0,
        vec![TimelineTrack::Property {
            target: TimelineTarget::SelfEntity,
            component_type: MATERIAL_ANIMATION_COMPONENT_ID.into(),
            field_path: "shader.flash_amount".into(),
            keyframes: vec![TimelineKeyframe {
                time_secs: 0.0,
                value: KeyframeValue::F32(0.625),
                interpolation: Default::default(),
            }],
        }],
    )
    .unwrap();
    let mut player = TimelinePlayer::new(add_asset(world, timeline).unwrap());
    player.clock = nara_animation::SimClock::Fixed;
    let entity = world.spawn((Sprite::default(), flash(0.25), player)).id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<Overrides>(entity)
            .unwrap()
            .get(&Target::ShaderParameter("flash_amount".into())),
        Some(Value::F32(0.625))
    );
    app.world_mut()
        .unwrap()
        .get_mut::<TimelinePlayer>(entity)
        .unwrap()
        .stop();
    app.step_fixed(STEP).unwrap();
    assert!(app.world().get::<Overrides>(entity).is_none());
}

#[test]
fn material_graph_blends_from_the_binding_and_releases_on_removal() {
    use nara_animation::graph::{
        AddLayerNode, AnimParam, AnimParameter, AnimationGraph, AnimationGraphPlayer,
        AnimationNode, ClipNode, LayerMode, LayerWeight,
    };
    let mut app = app();
    let world = app.world_mut().unwrap();
    let mut clip = |path, value| {
        let track = PropertyTrack::new(
            None,
            ComponentTypeId::new(MATERIAL_ANIMATION_COMPONENT_ID),
            path,
            vec![PropertyKeyframe::new(Duration::ZERO, value, Easing::Linear)],
        )
        .unwrap();
        let clip =
            PropertyAnimationClip::new(STEP * 4, PropertyPlaybackMode::Loop, vec![track], vec![])
                .unwrap();
        ClipNode::new(add_asset(world, clip).unwrap()).into()
    };
    let target = Target::ShaderParameter("flash_amount".into());
    let graph = AnimationGraph::new(
        AnimationNode::AddLayer(AddLayerNode {
            base: Box::new(clip(
                Target::BaseColor.field_path(),
                KeyframeValue::Color(Color::WHITE),
            )),
            layer: Box::new(clip(target.field_path(), KeyframeValue::F32(1.0))),
            mask: None,
            mode: LayerMode::Override,
            weight: LayerWeight::Parameter("weight".into()),
        }),
        [AnimParameter::new("weight", AnimParam::Float(0.5))],
    )
    .unwrap();
    let graph = add_asset(world, graph).unwrap();
    let entity = world
        .spawn((
            Sprite::default(),
            flash(0.25),
            AnimationGraphPlayer::new(graph),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<Overrides>(entity).unwrap().get(&target),
        Some(Value::F32(0.625))
    );
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .set_parameter("weight", AnimParam::Float(0.0))
        .unwrap();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        flash(0.25).with_overrides(world.get::<Overrides>(entity).unwrap()),
        flash(0.25)
    );
    assert!(
        world
            .get::<Overrides>(entity)
            .unwrap()
            .get(&target)
            .is_none()
    );
    world.entity_mut(entity).insert(flash(0.75));
    world
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .set_parameter("weight", AnimParam::Float(0.5))
        .unwrap();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<Overrides>(entity).unwrap().get(&target),
        Some(Value::F32(0.875))
    );
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world.get::<Overrides>(entity).unwrap().get(&target),
        Some(Value::F32(0.875))
    );
    world.entity_mut(entity).remove::<AnimationGraphPlayer>();
    world.flush();
    assert!(world.get::<Overrides>(entity).is_none());
}

#[test]
fn material_wrong_type_aborts_the_whole_sample() {
    let mut app = app();
    let tween = Tween2d::new(STEP, Easing::Linear)
        .with_material_base_color(Color::WHITE, Color::BLACK)
        .with_material_parameter("flash_amount", Vec2::ZERO, Vec2::ONE);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Sprite::default(), flash(0.0), tween))
        .id();
    app.step_fixed(STEP).unwrap();
    assert!(app.world().get::<Overrides>(entity).is_none());
    assert_eq!(
        app.world().get::<Tween2d>(entity).unwrap().error(),
        Some(&PropertyAnimationError::WrongValue(
            material_parameter_path("flash_amount")
        ))
    );
}
