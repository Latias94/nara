use super::*;
use nara_animation::{
    SimClock, TweenSequence, Tweens,
    graph::{AnimationGraph, AnimationGraphPlayer, ClipNode},
};
use nara_asset::Assets;

fn flash_target() -> Target {
    Target::ShaderParameter("flash_amount".into())
}

fn material_clip(tint: Option<Color>, amount: Option<f32>) -> PropertyAnimationClip {
    let tracks = tint
        .map(|color| (Target::BaseColor, KeyframeValue::Color(color)))
        .into_iter()
        .chain(amount.map(|v| (flash_target(), KeyframeValue::F32(v))))
        .map(|(target, value)| {
            PropertyTrack::new(
                None,
                ComponentTypeId::new(MATERIAL_ANIMATION_COMPONENT_ID),
                target.field_path(),
                vec![PropertyKeyframe::new(Duration::ZERO, value, Easing::Step)],
            )
            .unwrap()
        })
        .collect();
    PropertyAnimationClip::new(STEP * 10, PropertyPlaybackMode::Loop, tracks, vec![]).unwrap()
}

#[test]
fn material_rollback_merges_fixed_fields_and_retains_presentation_owners() {
    for clock in [SimClock::Real, SimClock::Virtual] {
        let mut app = app();
        let mut authored = Overrides::default();
        authored.set(flash_target(), Value::F32(0.75)).unwrap();
        let slots = Tweens::new()
            .with_2d(
                Tween2d::new(STEP * 40, Easing::Linear)
                    .with_material_base_color(Color::BLACK, Color::WHITE),
            )
            .with_named_2d(
                "frame",
                Tween2d::new(STEP * 40, Easing::Linear)
                    .with_clock(clock)
                    .with_material_parameter("flash_amount", 0.0_f32, 1.0_f32),
            );
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((Sprite::default(), flash(0.5), authored, slots))
            .id();
        app.update_with_delta(STEP).unwrap();
        let saved = app.capture_fixed_timeline().unwrap();
        let digest = bytes(&app);
        let original = app.world().get::<Overrides>(entity).unwrap().clone();
        app.update_with_delta(STEP * 2).unwrap();
        let current = app
            .world()
            .get::<Overrides>(entity)
            .unwrap()
            .get(&flash_target());
        assert_ne!(current, original.get(&flash_target()));
        app.restore_fixed_timeline(&saved).unwrap();
        assert_eq!(bytes(&app), digest);
        let restored = app.world().get::<Overrides>(entity).unwrap();
        assert_eq!(restored.base_color(), original.base_color());
        assert_eq!(restored.get(&flash_target()), current);
        app.world_mut()
            .unwrap()
            .get_mut::<Tweens>(entity)
            .unwrap()
            .remove_named("frame");
        app.update_with_delta(STEP).unwrap();
        assert_eq!(
            app.world()
                .get::<Overrides>(entity)
                .unwrap()
                .get(&flash_target()),
            Some(Value::F32(0.75))
        );
    }
}

#[test]
fn material_cancelling_a_cloned_running_tween_only_releases_its_entity() {
    let mut app = app();
    let tween =
        Tween2d::new(STEP * 8, Easing::Linear).with_material_base_color(Color::BLACK, Color::WHITE);
    let a = app
        .world_mut()
        .unwrap()
        .spawn((Sprite::default(), tween))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    let running = world.get::<Tween2d>(a).unwrap().clone();
    let b = world.spawn((Sprite::default(), running)).id();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    let held = world.get::<Overrides>(b).unwrap().clone();
    world.get_mut::<Tween2d>(b).unwrap().pause();
    world.get_mut::<Tween2d>(a).unwrap().cancel();
    app.step_fixed(STEP).unwrap();
    assert!(app.world().get::<Overrides>(a).is_none());
    assert_eq!(app.world().get::<Overrides>(b), Some(&held));
}

#[test]
fn material_failed_single_concurrent_and_sequence_tweens_release_prior_samples() {
    use nara_scene::spatial::Transform;
    let mut app = app();
    let tween = Tween2d::new(STEP * 4, Easing::Linear)
        .with_material_base_color(Color::BLACK, Color::WHITE)
        .with_translation(Vec2::ZERO, Vec2::ONE);
    let world = app.world_mut().unwrap();
    let entities = [
        world.spawn(tween.clone()).id(),
        world.spawn(Tweens::new().with_2d(tween.clone())).id(),
        world.spawn(TweenSequence::new().then_2d(tween)).id(),
    ];
    for entity in entities {
        world
            .entity_mut(entity)
            .insert((Sprite::default(), Transform::default()));
    }
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    for entity in entities {
        assert!(world.get::<Overrides>(entity).is_some());
        world.entity_mut(entity).remove::<Transform>();
    }
    app.step_fixed(STEP).unwrap();
    for entity in entities {
        assert!(app.world().get::<Overrides>(entity).is_none());
    }
    assert!(
        app.world()
            .get::<Tween2d>(entities[0])
            .unwrap()
            .error()
            .is_some()
    );
    assert!(
        app.world()
            .get::<TweenSequence>(entities[2])
            .unwrap()
            .error()
            .is_some()
    );
}

#[test]
fn material_disabled_owner_releases_on_player_removal() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_asset(world, material_clip(Some(Color::BLACK), None)).unwrap();
    let entity = world
        .spawn((Sprite::default(), AnimationPlayer::new(clip)))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.get::<Overrides>(entity).is_some());
    world
        .entity_mut(entity)
        .insert(nara_ecs::Disabled)
        .remove::<AnimationPlayer>();
    world.flush();
    assert!(world.get::<Overrides>(entity).is_none());
}

#[test]
fn material_graph_takeover_protects_its_fields_and_releases_dropped_base_tracks() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let clip = add_asset(world, material_clip(Some(Color::BLACK), Some(0.75))).unwrap();
    let graph_clip = add_asset(world, material_clip(Some(Color::WHITE), None)).unwrap();
    let graph = add_asset(
        world,
        AnimationGraph::new(ClipNode::new(graph_clip).into(), []).unwrap(),
    )
    .unwrap();
    let entity = world
        .spawn((Sprite::default(), flash(0.0), AnimationPlayer::new(clip)))
        .id();
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(AnimationGraphPlayer::new(graph));
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    world
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .pause();
    world.get_mut::<AnimationPlayer>(entity).unwrap().stop();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    let fields = world.get::<Overrides>(entity).unwrap();
    assert_eq!(fields.base_color(), Some(Color::WHITE));
    assert_eq!(fields.get(&flash_target()), None);
    world
        .resource_mut::<Assets<PropertyAnimationClip>>()
        .insert(graph_clip, material_clip(None, Some(0.5)));
    world
        .get_mut::<AnimationGraphPlayer>(entity)
        .unwrap()
        .resume();
    app.step_fixed(STEP).unwrap();
    let fields = app.world().get::<Overrides>(entity).unwrap();
    assert_eq!(fields.base_color(), None);
    assert_eq!(fields.get(&flash_target()), Some(Value::F32(0.5)));
}

#[test]
fn material_crossfade_blends_tint_and_base_color_as_one_field() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let track = PropertyTrack::new(
        None,
        ComponentTypeId::new(MATERIAL_ANIMATION_COMPONENT_ID),
        "tint".parse().unwrap(),
        vec![PropertyKeyframe::new(
            Duration::ZERO,
            KeyframeValue::Color(Color::BLACK),
            Easing::Step,
        )],
    )
    .unwrap();
    let from = add_asset(
        world,
        PropertyAnimationClip::new(STEP * 10, PropertyPlaybackMode::Loop, vec![track], vec![])
            .unwrap(),
    )
    .unwrap();
    let to = add_asset(world, material_clip(Some(Color::WHITE), None)).unwrap();
    let mut player = AnimationPlayer::new(from);
    player.cross_fade_to(to, STEP * 2);
    let entity = world.spawn((Sprite::default(), player)).id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<Overrides>(entity).unwrap().base_color(),
        Some(Color::rgba(0.5, 0.5, 0.5, 1.0))
    );
}

#[test]
fn material_source_switch_releases_fields_from_the_previous_clip() {
    use nara_asset::{
        AssetAppExt, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource, load_asset_sync,
        source::{MemoryAssetSource, asset_id_path},
    };
    use nara_scene::components::AnimationSource;
    let mut app = app();
    let [a, b] =
        [1, 2].map(|n| nara_core::AssetId::try_from_uuid(uuid::Uuid::from_u128(n)).unwrap());
    let mut files = MemoryAssetSource::new();
    for (id, clip) in [
        (a, material_clip(Some(Color::BLACK), None)),
        (b, material_clip(None, Some(0.75))),
    ] {
        files
            .insert(&asset_id_path(id), clip.encode_cooked().unwrap())
            .unwrap();
    }
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [a, b].map(|id| (id, NpakEntryKind::PropertyAnimation)),
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    for id in [a, b] {
        load_asset_sync::<PropertyAnimationClip>(world, id).unwrap();
    }
    let entity = world
        .spawn((Sprite::default(), flash(0.0), AnimationSource { clip: a }))
        .id();
    app.step_fixed(STEP).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world.get::<Overrides>(entity).unwrap().base_color(),
        Some(Color::BLACK)
    );
    world.get_mut::<AnimationSource>(entity).unwrap().clip = b;
    app.step_fixed(STEP).unwrap();
    let fields = app.world().get::<Overrides>(entity).unwrap();
    assert_eq!(fields.base_color(), None);
    assert_eq!(fields.get(&flash_target()), Some(Value::F32(0.75)));
}

#[test]
fn material_timeline_replay_with_no_driver_releases_only_dropped_tracks() {
    use nara_animation::timeline::{
        TimelineAsset, TimelineKeyframe, TimelinePlayer, TimelinePlugin, TimelineTarget,
        TimelineTrack,
    };
    let property = |path: &str, value| TimelineTrack::Property {
        target: TimelineTarget::SelfEntity,
        component_type: MATERIAL_ANIMATION_COMPONENT_ID.into(),
        field_path: path.into(),
        keyframes: vec![TimelineKeyframe {
            time_secs: 0.0,
            value,
            interpolation: Default::default(),
        }],
    };
    let tint = property("tint", KeyframeValue::Color(Color::BLACK));
    let amount = property("shader.flash_amount", KeyframeValue::F32(0.5));
    for replacement in [vec![], vec![tint.clone()]] {
        let mut app = app();
        app.add_plugin(TimelinePlugin).unwrap();
        let world = app.world_mut().unwrap();
        let handle = add_asset(
            world,
            TimelineAsset::new(1.0, vec![tint.clone(), amount.clone()]).unwrap(),
        )
        .unwrap();
        let mut player = TimelinePlayer::new(handle);
        player.clock = SimClock::Fixed;
        let entity = world.spawn((Sprite::default(), flash(0.125), player)).id();
        app.step_fixed_simulation(STEP).unwrap();
        let checkpoint = app.capture_fixed_timeline().unwrap();
        for replay in [false, true] {
            if replay {
                app.restore_fixed_timeline(&checkpoint).unwrap();
            }
            assert_eq!(
                app.world()
                    .get::<Overrides>(entity)
                    .unwrap()
                    .get(&flash_target()),
                Some(Value::F32(0.5))
            );
            app.world_mut()
                .unwrap()
                .resource_mut::<Assets<TimelineAsset>>()
                .insert(
                    handle,
                    TimelineAsset::new(1.0, replacement.clone()).unwrap(),
                );
            app.step_fixed_simulation(STEP).unwrap();
            let fields = app.world().get::<Overrides>(entity);
            assert_eq!(fields.and_then(|o| o.get(&flash_target())), None);
            assert_eq!(
                fields.and_then(Overrides::base_color),
                (!replacement.is_empty()).then_some(Color::BLACK)
            );
        }
    }
}

#[test]
fn material_readers_on_mixed_entities_work_in_both_registration_orders() {
    use nara_asset::model::{Material3dAsset, Material3dDescriptor};
    use nara_render_data::material_animation::{MaterialBinding, register_material_animation};
    use nara_scene::render_assets::StandardMaterial;

    let register_standard = |app: &mut App| {
        register_material_animation(app, "3d.standard", |world, entity, target| {
            let Some(base) = world.get::<StandardMaterial>(entity) else {
                return MaterialBinding::Unhandled;
            };
            if matches!(target, Target::ShaderParameter(_)) {
                return MaterialBinding::Unhandled;
            }
            base.0
                .inline_asset()
                .map_or(MaterialBinding::Waiting, |asset| {
                    MaterialBinding::surface(target, asset.descriptor())
                })
        })
    };
    for sprite_first in [false, true] {
        let mut app = App::new();
        app.add_plugin(TweenPlugin).unwrap();
        if sprite_first {
            app.add_plugin(SpritePropertyAnimationPlugin).unwrap();
            register_standard(&mut app).unwrap();
        } else {
            register_standard(&mut app).unwrap();
            app.add_plugin(SpritePropertyAnimationPlugin).unwrap();
        }
        let stock = StandardMaterial::from_asset(std::sync::Arc::new(
            Material3dAsset::new(Material3dDescriptor::default()).unwrap(),
        ));
        let tween = nara_animation::Tween3d::new(STEP * 2, Easing::Linear)
            .with_material_roughness(0.0, 1.0)
            .with_material_parameter("flash_amount", 1.0_f32, 0.5_f32);
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((Sprite::default(), flash(0.0), stock, tween))
            .id();
        app.step_fixed(STEP).unwrap();
        let fields = app.world().get::<Overrides>(entity).unwrap();
        assert_eq!(fields.get(&Target::Roughness), Some(Value::F32(0.5)));
        assert_eq!(fields.get(&flash_target()), Some(Value::F32(0.75)));
    }
}

#[test]
fn material_active_tween_keeps_sampling_across_missing_candidate_fields() {
    use nara_render_2d::material::combat_fx::{Outline, outline};
    let mut app = app();
    let tween = Tween2d::new(STEP * 4, Easing::Linear).with_material_parameter(
        "flash_amount",
        1.0_f32,
        0.0_f32,
    );
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Sprite::default(), flash(0.25), tween))
        .id();
    app.step_fixed(STEP).unwrap();
    let incompatible = outline(Outline {
        outline_color: Color::WHITE,
        thickness_uv: Vec2::ONE,
    })
    .unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(incompatible);
    app.step_fixed(STEP).unwrap();
    let fields = app.world().get::<Overrides>(entity).unwrap();
    assert_eq!(fields.get(&flash_target()), Some(Value::F32(0.5)));
    app.world_mut()
        .unwrap()
        .get_mut::<Tween2d>(entity)
        .unwrap()
        .cancel();
    app.step_fixed(STEP).unwrap();
    assert!(app.world().get::<Overrides>(entity).is_none());
}

#[test]
fn material_signed_zero_changes_uniform_bytes_but_preserves_fixed_digest() {
    let mut app = app();
    let mut fields = Overrides::default();
    fields.set(flash_target(), Value::F32(0.0)).unwrap();
    let entity = app.world_mut().unwrap().spawn(fields).id();
    let digest = bytes(&app);
    let binding = flash(0.0);
    app.world_mut()
        .unwrap()
        .get_mut::<Overrides>(entity)
        .unwrap()
        .set(flash_target(), Value::F32(-0.0))
        .unwrap();
    let updated = binding.with_overrides(app.world().get::<Overrides>(entity).unwrap());
    assert_ne!(binding.uniform_bytes(), updated.uniform_bytes());
    assert_eq!(bytes(&app), digest);
}

#[test]
fn material_rollback_prunes_new_fixed_fields_and_restores_missing_simulation_state() {
    use nara_app::FixedCheckpoint;
    let mut app = app();
    let slots = Tweens::new()
        .with_2d(
            Tween2d::new(STEP * 8, Easing::Linear)
                .with_clock(SimClock::Virtual)
                .with_material_parameter("flash_amount", 1.0_f32, 0.0_f32),
        )
        .with_2d(
            Tween2d::new(STEP * 8, Easing::Linear)
                .with_material_base_color(Color::BLACK, Color::WHITE),
        );
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Sprite::default(), flash(0.0), slots))
        .id();
    let empty = app.capture_fixed_timeline().unwrap();
    app.update_with_delta(STEP * 2).unwrap();
    let both = app.capture_fixed_timeline().unwrap();
    let fields = app.world().get::<Overrides>(entity).unwrap();
    let tint = fields.base_color().unwrap();
    let amount = fields.get(&flash_target()).unwrap();
    app.restore_fixed_timeline(&empty).unwrap();
    let fields = app.world().get::<Overrides>(entity).unwrap();
    assert!(!fields.fixed());
    assert_eq!(fields.get(&flash_target()), Some(amount));
    assert_eq!(fields.base_color(), None);
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Overrides>();
    app.restore_fixed_timeline(&both).unwrap();
    let fields = app.world().get::<Overrides>(entity).unwrap();
    assert_eq!(fields.get(&flash_target()), None);
    assert_eq!(fields.base_color(), Some(tint));
}
