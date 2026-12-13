use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use nara_animation::{
    AnimationPlayer, AnimationPlugin, Easing, KeyframeValue, PropertyAnimationClip,
    PropertyAnimationEvent, PropertyKeyframe, PropertyMarker, PropertyPlaybackMode, PropertyTrack,
    Tween2d, TweenEvent, TweenPlugin,
};
use nara_app::{App, SimClock};
use nara_asset::{
    AssetAppExt, AssetPlugin, Assets, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
    add_asset,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::{AssetId, EntityUuid, Quat, Vec2, Vec3};
use nara_ecs::{Component, Messages};
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog, ComponentTypeId, Schema};
use nara_scene::{
    RegisterSceneComponent, SceneManager, ScenePlugin, SceneRegistry,
    authoring::{PrefabInstance, RawRon, SceneDocument, SceneEntity, prefab::expand_prefabs},
    components::AnimationSource,
    cook::{cook_flattened_scene, cook_scene},
    cooked::{CookedScene, CookedSceneError},
    spatial::{
        GlobalTransform3d, MorphWeights3d, Spatial3dPlugin, Transform2d, Transform3d, Visibility,
    },
    switch_scene_sync,
};
use uuid::Uuid;

const STEP: Duration = Duration::from_millis(10);

#[derive(Component, Schema)]
#[schema(
    crate = "nara_reflect",
    id = "fixture.AnimationTarget",
    version = 1,
    field_capabilities(scene, inspect, edit)
)]
struct AnimationTarget {
    position: Vec2,
    charges: u32,
}

fn keys(from: KeyframeValue, to: KeyframeValue) -> Vec<PropertyKeyframe> {
    vec![
        PropertyKeyframe::new(Duration::ZERO, from, Easing::Linear),
        PropertyKeyframe::new(STEP * 2, to, Easing::Linear),
    ]
}

#[test]
fn authored_animation_targets_survive_scene_loading_cook_and_play_snapshots() {
    let asset_id = |number| AssetId::try_from_uuid(Uuid::from_u128(number)).unwrap();
    let entity_id = |number| EntityUuid::try_from_uuid(Uuid::from_u128(number)).unwrap();
    let document = |number, entities| {
        let mut document = SceneDocument::new(Uuid::from_u128(number).to_string().parse().unwrap());
        document.entities = entities;
        document
    };
    let target = |number, parent| {
        let mut row = SceneEntity::new(entity_id(number), "Target");
        row.parent = parent;
        row.set(&Transform2d::default()).unwrap();
        row
    };
    let mount = |number, parent, asset| {
        let mut row = SceneEntity::new(entity_id(number), "Instance");
        row.parent = parent;
        row.prefab = Some(PrefabInstance {
            asset,
            overrides: BTreeMap::new(),
            added_components: BTreeMap::new(),
            removed_components: Default::default(),
        });
        row
    };
    let (scene, inner, outer, clip, override_clip) = (
        asset_id(1),
        asset_id(2),
        asset_id(3),
        asset_id(4),
        asset_id(5),
    );
    let mut player = SceneEntity::new(entity_id(12), "Non-root player");
    player.parent = Some(entity_id(10));
    player.set(&AnimationSource { clip }).unwrap();
    let inner_prefab = document(
        2,
        vec![
            target(10, None),
            target(11, Some(entity_id(10))),
            player,
            target(13, Some(entity_id(10))),
        ],
    );
    let outer_prefab = document(
        3,
        vec![target(20, None), mount(21, Some(entity_id(20)), inner)],
    );
    let mut overridden = mount(103, None, inner);
    overridden.prefab.as_mut().unwrap().overrides.insert(
        format!("child:{}/nara.AnimationSource::clip", entity_id(12)),
        RawRon::from_ron(&format!("\"{override_clip}\"")).unwrap(),
    );
    let source = document(
        1,
        vec![
            target(11, None),
            mount(100, None, inner),
            mount(101, None, outer),
            mount(102, None, outer),
            overridden,
        ],
    );
    let catalog = ComponentSchemaCatalog::from_components(
        nara_scene::components::builtin_component_schemas().unwrap(),
    )
    .unwrap();
    let prefabs = BTreeMap::from([(inner, inner_prefab), (outer, outer_prefab)]);
    let load = |id| prefabs.get(&id).cloned().ok_or("missing prefab");
    let expanded = expand_prefabs(&source, &catalog, load).unwrap();
    let snapshot = SceneDocument::parse(&expanded.document.to_ron().unwrap()).unwrap();
    assert_eq!(
        snapshot.animation_targets,
        expanded.document.animation_targets
    );
    let cooked = cook_scene(&source, &catalog, load).unwrap();
    let mut invalid_binding = cooked.bytes.clone();
    invalid_binding.last_chunk_mut::<4>().unwrap().fill(0xff);
    assert!(matches!(
        CookedScene::parse(&invalid_binding),
        Err(CookedSceneError::Format(
            "invalid animation target bindings"
        ))
    ));
    let mut reindexed_snapshot = snapshot.clone();
    reindexed_snapshot.animation_targets = Default::default();
    reindexed_snapshot
        .animation_targets
        .extend_from(&snapshot.animation_targets, |_| true);
    assert_eq!(
        cook_flattened_scene(&reindexed_snapshot, &catalog)
            .unwrap()
            .bytes,
        cooked.bytes
    );
    let clip_ron = |target, value: f32| {
        format!(
            r#"PropertyAnimationClip(
        duration_ns: 20_000_000,
        tracks: [(
            target_child: Some("{}"),
            component: "nara.Transform2d",
            path: "translation.x",
            keyframes: [(time_ns: 0, value: F32({value:?}))],
        )],
    )"#,
            entity_id(target)
        )
    };
    let kinds = [
        (scene, NpakEntryKind::Scene),
        (clip, NpakEntryKind::PropertyAnimation),
        (override_clip, NpakEntryKind::PropertyAnimation),
    ];

    for (mode, scene_bytes) in [
        (
            RuntimeAssetMode::Source,
            source.to_ron().unwrap().into_bytes(),
        ),
        (
            RuntimeAssetMode::Source,
            snapshot.to_ron().unwrap().into_bytes(),
        ),
        (RuntimeAssetMode::Cooked, cooked.bytes),
    ] {
        let mut files = MemoryAssetSource::new();
        files.insert(&asset_id_path(scene), scene_bytes).unwrap();
        for (&id, prefab) in &prefabs {
            files
                .insert(&asset_id_path(id), prefab.to_ron().unwrap().into_bytes())
                .unwrap();
        }
        for (id, text) in [
            (clip, clip_ron(11, 4.0)),
            (override_clip, clip_ron(11, 9.0)),
        ] {
            let bytes = match mode {
                RuntimeAssetMode::Source => text.into_bytes(),
                RuntimeAssetMode::Cooked => PropertyAnimationClip::from_ron(&text)
                    .unwrap()
                    .encode_cooked()
                    .unwrap(),
            };
            files.insert(&asset_id_path(id), bytes).unwrap();
        }
        let mut app = App::new();
        app.add_plugins((
            ComponentRegistryPlugin,
            AssetPlugin,
            ScenePlugin,
            AnimationPlugin,
        ))
        .unwrap();
        app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
            mode, files, kinds,
        ))
        .unwrap();
        let instance = switch_scene_sync(app.world_mut().unwrap(), scene).unwrap();
        app.step_fixed(STEP).unwrap();
        let world = app.world();
        let entities = world.resource::<SceneManager>().entities(instance).unwrap();
        let x = |id| {
            world
                .get::<Transform2d>(entities[&id])
                .unwrap()
                .translation
                .x
        };
        let target_path = |instance, path: &[EntityUuid]| {
            expanded
                .resolve_target(entity_id(instance), path)
                .unwrap()
                .id
        };
        assert_eq!(
            x(entity_id(11)),
            9.0,
            "the mount override uses the scene scope first"
        );
        assert_eq!(x(target_path(103, &[entity_id(11)])), 0.0);
        assert_eq!(x(target_path(100, &[entity_id(11)])), 4.0);
        for instance in [101, 102] {
            let target = target_path(instance, &[entity_id(21), entity_id(11)]);
            assert_eq!(
                x(target),
                4.0,
                "the nested authored scope must shadow the scene UUID"
            );
        }
        let player = |instance| {
            let owner = target_path(instance, &[entity_id(21), entity_id(12)]);
            world
                .get::<AnimationPlayer>(entities[&owner])
                .unwrap()
                .clip()
        };
        assert_eq!(player(101), player(102));
        let shared = player(101);
        let new_target = entities[&target_path(101, &[entity_id(21), entity_id(13)])];
        let owner = entities[&target_path(101, &[entity_id(21), entity_id(12)])];
        let other_owner = entities[&target_path(102, &[entity_id(21), entity_id(12)])];
        let scoped_id = target_path(101, &[entity_id(21), entity_id(11)]);
        let scoped_target = entities[&scoped_id];
        let scene_target = entities[&entity_id(11)];
        let override_handle = world
            .get::<AnimationPlayer>(entities[&target_path(103, &[entity_id(12)])])
            .unwrap()
            .clip();
        app.step_fixed(STEP).unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<PropertyAnimationClip>>()
            .insert(
                shared,
                PropertyAnimationClip::from_ron(&clip_ron(13, 7.0)).unwrap(),
            );
        app.step_fixed(STEP).unwrap();
        assert_eq!(
            app.world()
                .get::<Transform2d>(new_target)
                .unwrap()
                .translation
                .x,
            7.0
        );

        let world = app.world_mut().unwrap();
        let manual = add_asset(
            world,
            PropertyAnimationClip::from_ron(&clip_ron(11, 12.0)).unwrap(),
        )
        .unwrap();
        world
            .get_mut::<AnimationPlayer>(owner)
            .unwrap()
            .play(manual);
        world.get_mut::<AnimationSource>(other_owner).unwrap().clip = override_clip;
        app.step_fixed(STEP).unwrap();
        let world = app.world();
        let x = |entity| world.get::<Transform2d>(entity).unwrap().translation.x;
        assert_eq!(x(scoped_target), 12.0);
        assert_eq!(x(scene_target), 9.0);
        assert_eq!(
            world.get::<AnimationPlayer>(other_owner).unwrap().clip(),
            override_handle
        );

        let world = app.world_mut().unwrap();
        for entity in [owner, other_owner] {
            world.entity_mut(entity).remove::<AnimationSource>();
        }
        app.step_fixed(STEP).unwrap();
        let world = app.world();
        assert!(world.get::<AnimationPlayer>(other_owner).is_none());
        let player = world.get::<AnimationPlayer>(owner).unwrap();
        assert_eq!(player.clip(), manual);
        assert_eq!(player.elapsed(), STEP * 2);
        assert_eq!(
            world
                .get::<Transform2d>(scene_target)
                .unwrap()
                .translation
                .x,
            9.0
        );

        let world = app.world_mut().unwrap();
        let direct_track = PropertyTrack::new(
            Some(scoped_id),
            ComponentTypeId::new(Transform2d::COMPONENT_ID),
            "translation.x".parse().unwrap(),
            vec![PropertyKeyframe::new(
                Duration::ZERO,
                KeyframeValue::F32(20.0),
                Easing::Linear,
            )],
        )
        .unwrap();
        let direct = add_asset(
            world,
            PropertyAnimationClip::new(
                STEP * 2,
                PropertyPlaybackMode::Once,
                vec![direct_track],
                vec![],
            )
            .unwrap(),
        )
        .unwrap();
        world
            .get_mut::<AnimationPlayer>(owner)
            .unwrap()
            .play_weighted([(manual, 1.0), (direct, 1.0)])
            .unwrap();
        app.step_fixed(STEP).unwrap();
        let world = app.world();
        let x = |entity| world.get::<Transform2d>(entity).unwrap().translation.x;
        assert_eq!(x(scoped_target), 16.0);
        assert_eq!(x(scene_target), 9.0);
    }
}

#[test]
fn an_authored_clip_runs_on_fixed_time_and_addresses_a_custom_child_field() {
    let scene: AssetId = "0193f100-2222-7000-8000-000000000011".parse().unwrap();
    let asset: AssetId = "0193f100-2222-7000-8000-000000000012".parse().unwrap();
    let mut document = SceneDocument::new(scene.to_string().parse().unwrap());
    let mut root = SceneEntity::new(
        "4f99b200-2a5e-4872-8d3d-000000000001".parse().unwrap(),
        "Animated root",
    );
    let mut child = SceneEntity::new(
        "4f99b200-2a5e-4872-8d3d-000000000002".parse().unwrap(),
        "Animated child",
    );
    child.parent = Some(root.id);
    root.set(&AnimationSource { clip: asset }).unwrap();
    root.set(&Transform2d::default()).unwrap();
    root.set(&Transform3d::default()).unwrap();
    root.set(&Visibility::Visible).unwrap();
    child
        .set(&AnimationTarget {
            position: Vec2::new(0.0, 11.0),
            charges: 0,
        })
        .unwrap();
    let expected = (root.id, child.id);
    document.entities.extend([root, child]);
    let catalog = nara_reflect::ComponentSchemaCatalog::from_components([
        AnimationTarget::type_schema().unwrap(),
    ])
    .unwrap();
    let cooked = cook_flattened_scene(&document, &catalog).unwrap();
    let clip = PropertyAnimationClip::new(
        STEP * 2,
        PropertyPlaybackMode::Once,
        vec![
            PropertyTrack::new(
                Some(expected.1),
                ComponentTypeId::new(AnimationTarget::COMPONENT_ID),
                "position.x".parse().unwrap(),
                keys(KeyframeValue::F32(0.0), KeyframeValue::F32(5.0)),
            )
            .unwrap(),
            PropertyTrack::new(
                Some(expected.1),
                ComponentTypeId::new(AnimationTarget::COMPONENT_ID),
                "charges".parse().unwrap(),
                keys(KeyframeValue::I64(0), KeyframeValue::I64(3)),
            )
            .unwrap(),
            PropertyTrack::new(
                None,
                ComponentTypeId::new(Transform2d::COMPONENT_ID),
                "translation".parse().unwrap(),
                keys(
                    KeyframeValue::Vec2(Vec2::ZERO),
                    KeyframeValue::Vec2(Vec2::splat(8.0)),
                ),
            )
            .unwrap(),
            PropertyTrack::new(
                None,
                ComponentTypeId::new(Visibility::COMPONENT_ID),
                "mode".parse().unwrap(),
                keys(
                    KeyframeValue::String("visible".into()),
                    KeyframeValue::String("hidden".into()),
                ),
            )
            .unwrap(),
            PropertyTrack::new(
                None,
                ComponentTypeId::new(Transform3d::COMPONENT_ID),
                "translation".parse().unwrap(),
                keys(
                    KeyframeValue::Vec3(Vec3::ZERO),
                    KeyframeValue::Vec3(Vec3::Z * 6.0),
                ),
            )
            .unwrap(),
            PropertyTrack::new(
                None,
                ComponentTypeId::new(Transform3d::COMPONENT_ID),
                "rotation".parse().unwrap(),
                keys(
                    KeyframeValue::Quat(Quat::IDENTITY),
                    KeyframeValue::Quat(Quat::from_rotation_z(std::f32::consts::FRAC_PI_2)),
                ),
            )
            .unwrap(),
        ],
        vec![PropertyMarker {
            time: STEP,
            name: "middle".into(),
        }],
    )
    .unwrap();

    let mut files = MemoryAssetSource::new();
    files.insert(&asset_id_path(scene), cooked.bytes).unwrap();
    files
        .insert(&asset_id_path(asset), clip.encode_cooked().unwrap())
        .unwrap();
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        AnimationPlugin,
        Spatial3dPlugin,
    ))
    .unwrap();
    app.register_scene_component::<AnimationTarget>().unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [
            (scene, NpakEntryKind::Scene),
            (asset, NpakEntryKind::PropertyAnimation),
        ],
    ))
    .unwrap();
    let instance = switch_scene_sync(app.world_mut().unwrap(), scene).unwrap();
    let entities = app
        .world()
        .resource::<SceneManager>()
        .entities(instance)
        .unwrap();
    let (root, child) = (entities[&expected.0], entities[&expected.1]);
    let mut events = app
        .world()
        .resource::<Messages<PropertyAnimationEvent>>()
        .get_cursor_current();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<Transform2d>(root).unwrap().translation,
        Vec2::splat(4.0)
    );
    let global = app.world().get::<GlobalTransform3d>(root).unwrap();
    assert_eq!(global.translation(), Vec3::Z * 3.0);
    assert!(global.affine().transform_vector3(Vec3::X).abs_diff_eq(
        Vec3::new(
            std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
            0.0
        ),
        1.0e-5,
    ));
    assert_eq!(
        app.world().get::<AnimationTarget>(child).unwrap().position,
        Vec2::new(2.5, 11.0)
    );
    assert!(
        matches!(events.read(app.world().resource::<Messages<PropertyAnimationEvent>>()).next(), Some(PropertyAnimationEvent::Marker { entity, name, .. }) if *entity == root && name == "middle")
    );

    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<Visibility>(root),
        Some(&Visibility::Hidden)
    );
    assert_eq!(
        app.world().get::<AnimationTarget>(child).unwrap().charges,
        3
    );
    assert_eq!(
        app.world().get::<AnimationTarget>(child).unwrap().position,
        Vec2::new(5.0, 11.0)
    );
    let mut player = app
        .world_mut()
        .unwrap()
        .get_mut::<AnimationPlayer>(root)
        .unwrap();
    assert!(!player.is_playing() && player.error().is_none());
    player.resume();
    assert!(!player.is_playing());
    assert!(
        matches!(events.read(app.world().resource::<Messages<PropertyAnimationEvent>>()).next(), Some(PropertyAnimationEvent::Completed { entity, .. }) if *entity == root)
    );
}

#[test]
fn code_first_animation_drives_transform3d_without_scene_loading() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin, Spatial3dPlugin))
        .unwrap();
    let clip = PropertyAnimationClip::new(
        STEP * 2,
        PropertyPlaybackMode::Once,
        vec![
            PropertyTrack::new(
                None,
                ComponentTypeId::new(Transform3d::COMPONENT_ID),
                "translation".parse().unwrap(),
                keys(
                    KeyframeValue::Vec3(Vec3::ZERO),
                    KeyframeValue::Vec3(Vec3::Z * 6.0),
                ),
            )
            .unwrap(),
        ],
        vec![],
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = add_asset(world, clip).unwrap();
    let entity = world
        .spawn((Transform3d::default(), AnimationPlayer::new(handle)))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world()
            .get::<GlobalTransform3d>(entity)
            .unwrap()
            .translation(),
        Vec3::Z * 3.0
    );
}

#[test]
fn cooked_animation_drives_an_indexed_morph_weight_without_a_scene_registry() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin)).unwrap();
    let clip = PropertyAnimationClip::new(
        STEP * 2,
        PropertyPlaybackMode::Once,
        vec![
            PropertyTrack::new(
                None,
                ComponentTypeId::new(MorphWeights3d::COMPONENT_ID),
                "weights[1]".parse().unwrap(),
                keys(KeyframeValue::F32(0.25), KeyframeValue::F32(0.75)),
            )
            .unwrap(),
        ],
        vec![],
    )
    .unwrap();
    let clip = PropertyAnimationClip::from_cooked(&clip.encode_cooked().unwrap()).unwrap();
    let world = app.world_mut().unwrap();
    let handle = add_asset(world, clip).unwrap();
    let entity = world
        .spawn((
            MorphWeights3d {
                weights: vec![-0.5, 0.25],
            },
            AnimationPlayer::new(handle),
        ))
        .id();
    assert!(world.get_resource::<SceneRegistry>().is_none());

    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<MorphWeights3d>(entity).unwrap().weights,
        [-0.5, 0.5]
    );
    assert!(
        app.world()
            .get::<AnimationPlayer>(entity)
            .unwrap()
            .error()
            .is_none()
    );
}

#[test]
fn delayed_tween_completes_once_and_can_restart() {
    let mut app = App::new();
    app.add_plugins(TweenPlugin).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform2d::default(),
            Tween2d::new(STEP * 2, Easing::QuadIn)
                .with_delay(STEP * 2)
                .with_translation(Vec2::ZERO, Vec2::splat(8.0)),
        ))
        .id();
    let mut events = app
        .world()
        .resource::<Messages<TweenEvent>>()
        .get_cursor_current();
    for expected in [0.0, 0.0, 2.0, 8.0] {
        app.step_fixed(STEP).unwrap();
        assert_eq!(
            app.world().get::<Transform2d>(entity).unwrap().translation,
            Vec2::splat(expected)
        );
    }
    let id = app.world().get::<Tween2d>(entity).unwrap().id().unwrap();
    assert_eq!(
        events
            .read(app.world().resource::<Messages<TweenEvent>>())
            .cloned()
            .collect::<Vec<_>>(),
        [TweenEvent::Completed {
            id,
            entity,
            clock: SimClock::Fixed
        }]
    );
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        events
            .read(app.world().resource::<Messages<TweenEvent>>())
            .count(),
        0
    );
    app.world_mut()
        .unwrap()
        .get_mut::<Tween2d>(entity)
        .unwrap()
        .restart();
    assert_eq!(app.world().get::<Tween2d>(entity).unwrap().id(), None);
    app.step_fixed(STEP).unwrap();
    assert_ne!(
        app.world().get::<Tween2d>(entity).unwrap().id().unwrap(),
        id
    );
    app.step_fixed(STEP).unwrap();
    assert_eq!(
        app.world().get::<Transform2d>(entity).unwrap().translation,
        Vec2::ZERO
    );
}

#[test]
#[ignore = "reports warm headless animation throughput"]
fn benchmark_500_animated_transforms() {
    let clip = PropertyAnimationClip::new(
        STEP * 2,
        PropertyPlaybackMode::PingPong,
        vec![
            PropertyTrack::new(
                None,
                ComponentTypeId::new(Transform2d::COMPONENT_ID),
                "translation.x".parse().unwrap(),
                keys(KeyframeValue::F32(0.0), KeyframeValue::F32(10.0)),
            )
            .unwrap(),
        ],
        vec![],
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let clip = add_asset(world, clip).unwrap();
    world
        .spawn_batch((0..500).map(|_| (Transform2d::default(), AnimationPlayer::new(clip))))
        .for_each(drop);
    app.step_fixed(STEP).unwrap();
    let start = Instant::now();
    for _ in 0..240 {
        app.step_fixed(STEP).unwrap();
    }
    let average = start.elapsed() / 240;
    println!(
        "500 animated transforms averaged {:.1} µs per fixed tick",
        average.as_secs_f64() * 1e6
    );
    assert!(average < Duration::from_secs_f64(1.0 / 120.0));
}
