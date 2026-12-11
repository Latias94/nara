#![cfg(all(feature = "runtime", feature = "cook"))]

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use bevy_ecs::prelude::{ChildOf, Component, Entity, On, Res, Resource, World};
use nara_animation::{AnimationPlayer, AnimationPlugin, PropertyAnimationClip};
use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
    add_asset, load_asset_sync,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::{AssetId, EntityUuid, Vec2, Vec3};
use nara_reflect::{
    ComponentRegistryPlugin, ComponentSchemaCatalog, ComponentTypeId, ComponentValue, Schema,
    SchemaValue,
};
use nara_scene::{
    LiveEntityAddress, Name, PrefabInstantiateOptions, PrefabReady, RegisterSceneComponent,
    SceneAsset, SceneManager, ScenePlugin,
    authoring::{PrefabInstance, RawRon, SceneDocument, SceneEntity, prefab::expand_prefabs},
    components::AnimationSource,
    cook::{CookedPrefabOutput, cook_flattened_scene, cook_prefab},
    cooked::{CookedPrefab, CookedRegistry, CookedScene},
    instantiate_prefab_sync,
    spatial::{Transform2d, Transform3d, Visibility},
    switch_scene_asset_sync,
};
use uuid::Uuid;

const ROOT: u128 = u128::MAX;
const MOUNT: u128 = 20;
const ATTACHMENT: u128 = 21;
const TARGET: u128 = 31;
const PLAYER: u128 = 32;
const PREFAB: u128 = 100;
const DELEGATE: u128 = 101;
const INNER: u128 = 102;
const CLIP: u128 = 103;
const STEP: Duration = Duration::from_millis(10);

#[derive(Debug, PartialEq, SchemaValue)]
struct LinkRecord {
    peer: EntityUuid,
}

#[derive(Debug, PartialEq, SchemaValue)]
enum LinkChoice {
    #[schema(discriminant = 1)]
    Local { target: EntityUuid },
    #[schema(discriminant = 2)]
    None,
}

#[derive(Component, Debug, PartialEq, Schema)]
#[schema(id = "fixture.PrefabLinks", version = 1)]
struct Links {
    direct: EntityUuid,
    optional: Option<EntityUuid>,
    list: Vec<EntityUuid>,
    record: LinkRecord,
    choice: LinkChoice,
    dynamic: BTreeMap<String, ComponentValue>,
}

#[derive(Component, Debug, PartialEq, Schema)]
#[schema(id = "fixture.TargetSet", version = 1)]
struct TargetSet {
    targets: BTreeSet<EntityUuid>,
}

#[derive(Component, Debug, PartialEq, Schema)]
#[schema(id = "fixture.Target", version = 1, transparent)]
struct Target(EntityUuid);

impl Links {
    fn new(target: EntityUuid, parent: EntityUuid) -> Self {
        Self {
            direct: target,
            optional: Some(parent),
            list: vec![target, parent],
            record: LinkRecord { peer: target },
            choice: LinkChoice::Local { target: parent },
            dynamic: BTreeMap::from([(
                "links".into(),
                ComponentValue::List(vec![ComponentValue::map([
                    ("target", ComponentValue::EntityReference(target)),
                    ("parent", ComponentValue::EntityReference(parent)),
                    ("text", ComponentValue::String("keep me".into())),
                ])]),
            )]),
        }
    }
}

fn entity(number: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::from_u128(number)).unwrap()
}

fn asset(number: u128) -> AssetId {
    AssetId::try_from_uuid(Uuid::from_u128(number)).unwrap()
}

fn child(namespace: EntityUuid, segment: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::new_v5(
        &namespace.as_uuid(),
        entity(segment).as_uuid().as_bytes(),
    ))
    .unwrap()
}

fn document(number: u128, entities: Vec<SceneEntity>) -> SceneDocument {
    let mut document = SceneDocument::new(Uuid::from_u128(number).to_string().parse().unwrap());
    document.entities = entities;
    document
}

fn row(number: u128, name: &str, parent: Option<u128>) -> SceneEntity {
    let mut row = SceneEntity::new(entity(number), name);
    row.parent = parent.map(entity);
    row
}

fn mount(number: u128, parent: Option<u128>, prefab: u128) -> SceneEntity {
    let mut row = row(number, "", parent);
    row.prefab = Some(PrefabInstance::new(asset(prefab)));
    row
}

fn catalog() -> ComponentSchemaCatalog {
    let mut schemas = nara_scene::authoring::builtin_component_schemas().unwrap();
    schemas.extend([
        Links::type_schema().unwrap(),
        TargetSet::type_schema().unwrap(),
        Target::type_schema().unwrap(),
    ]);
    ComponentSchemaCatalog::from_components(schemas).unwrap()
}

fn registry() -> CookedRegistry {
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<Links>()
        .unwrap()
        .register::<TargetSet>()
        .unwrap()
        .register::<Target>()
        .unwrap();
    registry
}

fn nested_prefabs() -> BTreeMap<AssetId, SceneDocument> {
    let mut outer = mount(ROOT, None, DELEGATE);
    outer
        .set(&Transform3d::from_translation(Vec3::new(1.0, 2.0, 3.0)))
        .unwrap();
    let mut delegated_root = row(10, "Delegated root", None);
    delegated_root
        .set(&Transform2d::from_translation(Vec2::new(2.0, 3.0)))
        .unwrap();
    let mut nested_mount = mount(MOUNT, Some(10), INNER);
    nested_mount
        .set(&Links::new(entity(TARGET), entity(ATTACHMENT)))
        .unwrap();
    let component = ComponentTypeId::new(Links::COMPONENT_ID);
    let added = nested_mount.components.remove(&component).unwrap();
    let placement = nested_mount.prefab.as_mut().unwrap();
    placement.added_components.insert(component, added);
    placement
        .removed_components
        .insert(ComponentTypeId::new(Visibility::COMPONENT_ID));
    placement.overrides.insert(
        format!("child:{}/nara.Transform2d::translation.y", entity(TARGET)),
        RawRon::from_ron("5.0").unwrap(),
    );
    placement.overrides.insert(
        format!("child:{}/fixture.PrefabLinks::record.peer", entity(TARGET)),
        RawRon::from_ron(&format!("\"{}\"", entity(TARGET))).unwrap(),
    );
    placement.overrides.insert(
        format!("child:{}/nara.AnimationSource::clip", entity(PLAYER)),
        RawRon::from_ron(&format!("\"{}\"", asset(CLIP))).unwrap(),
    );

    let mut inner_root = row(30, "Inner root", None);
    inner_root.set(&Visibility::default()).unwrap();
    let mut target = row(TARGET, "Target", Some(30));
    target
        .set(&Transform2d::from_translation(Vec2::new(3.0, 4.0)))
        .unwrap();
    target.set(&Links::new(entity(PLAYER), entity(30))).unwrap();
    let mut player = row(PLAYER, "Player", Some(TARGET));
    player.set(&AnimationSource { clip: asset(CLIP) }).unwrap();

    BTreeMap::from([
        (asset(PREFAB), document(PREFAB, vec![outer])),
        (
            asset(DELEGATE),
            document(
                DELEGATE,
                vec![
                    row(ATTACHMENT, "Authored attachment", Some(MOUNT)),
                    nested_mount,
                    delegated_root,
                ],
            ),
        ),
        (
            asset(INNER),
            document(INNER, vec![target, inner_root, player]),
        ),
    ])
}

fn cook_nested(prefabs: &BTreeMap<AssetId, SceneDocument>) -> CookedPrefabOutput {
    cook_prefab(asset(PREFAB), &prefabs[&asset(PREFAB)], &catalog(), |id| {
        prefabs.get(&id).cloned().ok_or("no prefab")
    })
    .unwrap()
}

fn cook_single(doc: SceneDocument, schemas: &ComponentSchemaCatalog) -> CookedPrefabOutput {
    cook_prefab(asset(PREFAB), &doc, schemas, |_| Err("unexpected prefab")).unwrap()
}

fn animation(value: f32) -> PropertyAnimationClip {
    PropertyAnimationClip::from_ron(&format!(
        r#"PropertyAnimationClip(
        duration_ns: 20_000_000,
        tracks: [(target_child: Some("{}"), component: "nara.Transform2d", path: "translation.x",
            keyframes: [(time_ns: 0, value: F32({value:?}))])],
    )"#,
        entity(TARGET)
    ))
    .unwrap()
}

fn cooked_source(
    entries: impl IntoIterator<Item = (AssetId, NpakEntryKind, Vec<u8>)>,
) -> RuntimeAssetSource {
    let mut files = MemoryAssetSource::new();
    let mut kinds = Vec::new();
    for (id, kind, bytes) in entries {
        files.insert(&asset_id_path(id), bytes).unwrap();
        kinds.push((id, kind));
    }
    RuntimeAssetSource::from_memory_with_kinds(RuntimeAssetMode::Cooked, files, kinds)
}

fn app(source: RuntimeAssetSource) -> App {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        AnimationPlugin,
    ))
    .unwrap();
    app.set_asset_source(source).unwrap();
    app.register_scene_component::<Links>().unwrap();
    app.register_scene_component::<TargetSet>().unwrap();
    app.register_scene_component::<Target>().unwrap();
    app
}

fn nested_source(cooked: CookedPrefabOutput) -> RuntimeAssetSource {
    cooked_source([
        (asset(PREFAB), NpakEntryKind::Prefab, cooked.bytes),
        (
            asset(CLIP),
            NpakEntryKind::PropertyAnimation,
            animation(7.0).encode_cooked().unwrap(),
        ),
    ])
}

fn assert_component<T: Component + std::fmt::Debug + PartialEq>(
    left: (&World, Entity),
    right: (&World, Entity),
) {
    assert_eq!(left.0.get::<T>(left.1), right.0.get::<T>(right.1));
}

#[test]
fn cooked_prefab_is_isomorphic_to_static_expansion_with_a_delegated_root() {
    let mut prefabs = nested_prefabs();
    prefabs
        .get_mut(&asset(DELEGATE))
        .unwrap()
        .entities
        .iter_mut()
        .find(|row| row.id == entity(MOUNT))
        .unwrap()
        .set(&TargetSet {
            targets: BTreeSet::from([entity(ATTACHMENT), entity(TARGET)]),
        })
        .unwrap();
    assert!(child(child(entity(ROOT), MOUNT), TARGET) < child(entity(ROOT), ATTACHMENT));
    let cooked = cook_nested(&prefabs);
    assert_eq!(cooked.prefab_dependencies, [asset(DELEGATE), asset(INNER)]);
    assert_eq!(
        cooked.asset_dependencies,
        [AssetProductRef::primary(asset(CLIP))]
    );
    let mut reordered = prefabs.clone();
    for document in reordered.values_mut() {
        document.entities.reverse();
    }
    assert_eq!(cook_nested(&reordered).bytes, cooked.bytes);
    let prefab = CookedPrefab::parse(&cooked.bytes).unwrap();
    assert_eq!(prefab.root_slot() as usize, prefab.entity_count() - 1);
    assert_ne!(prefab.root_slot(), 0);
    let mut static_app = app(nested_source(cook_nested(&prefabs)));
    let mut prefab_app = app(nested_source(cook_nested(&prefabs)));

    for root in [entity(200), entity(201), entity(ROOT), entity(TARGET)] {
        let scene = document(900, vec![mount(root.as_uuid().as_u128(), None, PREFAB)]);
        let flattened = expand_prefabs(&scene, &catalog(), |id| {
            prefabs.get(&id).cloned().ok_or("no prefab")
        })
        .unwrap();
        let scene = cook_flattened_scene(&flattened.document, &catalog()).unwrap();
        let parsed = CookedScene::parse(&scene.bytes).unwrap();
        let registry = registry();
        let static_rows = parsed.prepare(&registry).unwrap();
        let prefab_rows = prefab.prepare(&registry, root).unwrap();
        let mounted = child(root, MOUNT);
        let target = child(mounted, TARGET);
        let player = child(mounted, PLAYER);
        let attachment = child(root, ATTACHMENT);
        for (id, parent) in [
            (root, None),
            (mounted, Some(root)),
            (target, Some(mounted)),
            (player, Some(target)),
            (attachment, Some(mounted)),
        ] {
            assert_eq!(static_rows.row(id).unwrap().parent(), parent);
            assert_eq!(prefab_rows.scene().row(id).unwrap().parent(), parent);
        }
        assert_eq!(prefab_rows.scene().rows().len(), 5);
        for authored in [
            entity(TARGET),
            entity(PLAYER),
            entity(30),
            entity(10),
            entity(ATTACHMENT),
        ] {
            assert_eq!(
                prefab_rows
                    .scene()
                    .row(player)
                    .unwrap()
                    .resolve_animation_target(authored),
                static_rows
                    .row(player)
                    .unwrap()
                    .resolve_animation_target(authored),
            );
        }
        let fallback = if root == entity(TARGET) { root } else { target };
        assert_eq!(
            prefab_rows
                .scene()
                .row(player)
                .unwrap()
                .resolve_animation_target(entity(TARGET)),
            fallback
        );

        let static_asset = SceneAsset::from_cooked(scene.bytes).unwrap();
        let static_instance =
            switch_scene_asset_sync(static_app.world_mut().unwrap(), asset(900), &static_asset)
                .unwrap();
        let runtime = instantiate_prefab_sync(
            prefab_app.world_mut().unwrap(),
            asset(PREFAB),
            PrefabInstantiateOptions::default().with_instance_uuid(root),
        )
        .unwrap();
        assert_eq!(runtime.root, runtime.entities[&root]);
        static_app.step_fixed(STEP).unwrap();
        prefab_app.step_fixed(STEP).unwrap();
        let static_world = static_app.world();
        let prefab_world = prefab_app.world();
        let static_entities = static_world
            .resource::<SceneManager>()
            .entities(static_instance)
            .unwrap();
        assert_eq!(
            static_entities.keys().collect::<Vec<_>>(),
            runtime.entities.keys().collect::<Vec<_>>()
        );
        for (&id, &runtime_entity) in &runtime.entities {
            let expected = (static_world, static_entities[&id]);
            let actual = (prefab_world, runtime_entity);
            assert_component::<Name>(expected, actual);
            assert_component::<Links>(expected, actual);
            assert_component::<TargetSet>(expected, actual);
            assert_component::<AnimationSource>(expected, actual);
            assert_component::<Transform2d>(expected, actual);
            assert_component::<Transform3d>(expected, actual);
            assert_component::<Visibility>(expected, actual);
            let parent_uuid = |world: &World, entity| {
                world.get::<ChildOf>(entity).map(|parent| {
                    world
                        .resource::<SceneManager>()
                        .address_of(world, parent.parent())
                        .unwrap()
                        .entity
                })
            };
            assert_eq!(
                parent_uuid(expected.0, expected.1),
                parent_uuid(actual.0, actual.1)
            );
        }
        assert_eq!(
            prefab_world.get::<Links>(runtime.entities[&mounted]),
            Some(&Links::new(fallback, attachment))
        );
        assert_eq!(
            prefab_world.get::<TargetSet>(runtime.entities[&mounted]),
            Some(&TargetSet {
                targets: BTreeSet::from([attachment, fallback]),
            })
        );
        let mut expected_links = Links::new(player, mounted);
        expected_links.record.peer = fallback;
        assert_eq!(
            prefab_world.get::<Links>(runtime.entities[&target]),
            Some(&expected_links)
        );
        assert!(
            prefab_world
                .get::<Visibility>(runtime.entities[&mounted])
                .is_none()
        );
        let target_x = if fallback == target { 7.0 } else { 3.0 };
        assert_eq!(
            prefab_world
                .get::<Transform2d>(runtime.entities[&target])
                .unwrap()
                .translation,
            Vec2::new(target_x, 5.0)
        );
        assert_eq!(
            prefab_world
                .get::<Transform2d>(runtime.entities[&fallback])
                .unwrap()
                .translation
                .x,
            7.0
        );
    }
}

#[test]
fn active_prefabs_have_independent_references_animation_and_unload() {
    let mut app = app(nested_source(cook_nested(&nested_prefabs())));
    let world = app.world_mut().unwrap();
    let spawn = |world: &mut World| {
        instantiate_prefab_sync(world, asset(PREFAB), PrefabInstantiateOptions::default()).unwrap()
    };
    let left = spawn(world);
    let right = spawn(world);
    assert_ne!(left.instance, right.instance);
    assert!(
        left.entities
            .keys()
            .all(|id| !right.entities.contains_key(id))
    );
    let left_mount = child(left.root_uuid, MOUNT);
    let right_mount = child(right.root_uuid, MOUNT);
    let left_target = child(left_mount, TARGET);
    let right_target = child(right_mount, TARGET);
    let player = left.entities[&child(left_mount, PLAYER)];
    let clip = add_asset(world, animation(19.0)).unwrap();
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<AnimationPlayer>(player)
        .unwrap()
        .play(clip);
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert_eq!(
        world
            .get::<Transform2d>(left.entities[&left_target])
            .unwrap()
            .translation
            .x,
        19.0
    );
    assert_eq!(
        world
            .get::<Transform2d>(right.entities[&right_target])
            .unwrap()
            .translation
            .x,
        7.0
    );
    for (spawn, mount, target) in [
        (&left, left_mount, left_target),
        (&right, right_mount, right_target),
    ] {
        let reference = &world.get::<Links>(spawn.entities[&mount]).unwrap().direct;
        let address = LiveEntityAddress {
            instance: spawn.instance,
            entity: *reference,
        };
        assert_eq!(
            world
                .resource::<SceneManager>()
                .resolve_live_entity(world, address),
            Some(spawn.entities[&target])
        );
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .despawn_scene(left.instance);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert!(
        left.entities
            .values()
            .all(|&entity| world.get_entity(entity).is_err())
    );
    assert!(
        right
            .entities
            .values()
            .all(|&entity| world.get_entity(entity).is_ok())
    );
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.state(left.instance), None);
    assert_eq!(manager.entities(right.instance), Some(&right.entities));
}

#[test]
fn animation_graph_attached_on_prefab_ready_targets_each_instances_own_children() {
    use nara_animation::{
        Easing, KeyframeValue, PropertyAnimationClip, PropertyKeyframe, PropertyPlaybackMode,
        PropertyTrack,
        graph::{AnimationGraph, AnimationGraphPlayer, AnimationNode, ClipNode},
    };

    const CHILD: u128 = 911;
    let mut root_row = row(ROOT, "Rig Root", None);
    root_row
        .set(&Transform2d::from_translation(Vec2::ZERO))
        .unwrap();
    let mut child_row = row(CHILD, "Rig Child", Some(ROOT));
    child_row
        .set(&Transform2d::from_translation(Vec2::new(1.0, 0.0)))
        .unwrap();
    let cooked_prefab = cook_single(document(910, vec![root_row, child_row]), &catalog()).bytes;

    let clip = PropertyAnimationClip::new(
        Duration::from_millis(500),
        PropertyPlaybackMode::Once,
        vec![
            PropertyTrack::new(
                Some(entity(CHILD)),
                ComponentTypeId::new(Transform2d::COMPONENT_ID),
                "translation.x".parse().unwrap(),
                vec![
                    PropertyKeyframe::new(Duration::ZERO, KeyframeValue::F32(1.0), Easing::Linear),
                    PropertyKeyframe::new(
                        Duration::from_millis(500),
                        KeyframeValue::F32(11.0),
                        Easing::Linear,
                    ),
                ],
            )
            .unwrap(),
        ],
        Vec::new(),
    )
    .unwrap();
    let graph_clip_id = asset(912);
    let mut app = app(cooked_source([
        (asset(PREFAB), NpakEntryKind::Prefab, cooked_prefab),
        (
            graph_clip_id,
            NpakEntryKind::PropertyAnimation,
            clip.encode_cooked().unwrap(),
        ),
    ]));

    let clip_handle =
        load_asset_sync::<PropertyAnimationClip>(app.world_mut().unwrap(), graph_clip_id).unwrap();
    let graph = AnimationGraph::new(AnimationNode::Clip(ClipNode::new(clip_handle)), []).unwrap();
    let graph_handle = add_asset(app.world_mut().unwrap(), graph).unwrap();

    #[derive(Resource)]
    struct SharedGraph(nara_asset::Handle<AnimationGraph>);

    app.world_mut()
        .unwrap()
        .insert_resource(SharedGraph(graph_handle));
    app.world_mut().unwrap().add_observer(
        |ready: On<PrefabReady>,
         graph: Res<SharedGraph>,
         mut commands: bevy_ecs::prelude::Commands| {
            commands
                .entity(ready.entity)
                .insert(AnimationGraphPlayer::new(graph.0));
        },
    );

    let first = instantiate_prefab_sync(
        app.world_mut().unwrap(),
        asset(PREFAB),
        PrefabInstantiateOptions::default().with_instance_uuid(entity(913)),
    )
    .unwrap();
    let second = instantiate_prefab_sync(
        app.world_mut().unwrap(),
        asset(PREFAB),
        PrefabInstantiateOptions::default().with_instance_uuid(entity(914)),
    )
    .unwrap();

    app.step_fixed(Duration::from_millis(250)).unwrap();

    let first_child = first.entities[&child(entity(913), CHILD)];
    let second_child = second.entities[&child(entity(914), CHILD)];
    assert_ne!(first_child, second_child);
    let world = app.world();
    assert!(
        world
            .get::<AnimationGraphPlayer>(first.root)
            .unwrap()
            .error()
            .is_none()
    );
    assert!(
        world
            .get::<AnimationGraphPlayer>(second.root)
            .unwrap()
            .error()
            .is_none()
    );
    assert!((world.get::<Transform2d>(first_child).unwrap().translation.x - 6.0).abs() < 1e-3);
    assert!(
        (world
            .get::<Transform2d>(second_child)
            .unwrap()
            .translation
            .x
            - 6.0)
            .abs()
            < 1e-3
    );
}

#[test]
fn prefab_commands_hydrate_valid_clips_and_fail_on_truncated_clips() {
    use bevy_ecs::message::Messages;
    use nara_scene::{PrefabCommandsExt, SceneEvent};

    #[derive(Default, Resource)]
    struct ReadyEvents(Vec<PrefabReady>);

    let valid_prefab = asset(920);
    let broken_prefab = asset(921);
    let valid_clip = asset(922);
    let broken_clip = asset(923);
    let build_prefab = |prefab_id: AssetId, clip_id: AssetId| {
        let mut target = row(TARGET, "Animated", None);
        target
            .set(&Transform2d::from_translation(Vec2::ZERO))
            .unwrap();
        target.set(&AnimationSource { clip: clip_id }).unwrap();
        let doc = document(prefab_id.as_uuid().as_u128(), vec![target]);
        cook_prefab(prefab_id, &doc, &catalog(), |_| Err("unexpected prefab")).unwrap()
    };
    let valid_cooked = build_prefab(valid_prefab, valid_clip);
    let broken_cooked = build_prefab(broken_prefab, broken_clip);
    let mut app = app(cooked_source([
        (valid_prefab, NpakEntryKind::Prefab, valid_cooked.bytes),
        (broken_prefab, NpakEntryKind::Prefab, broken_cooked.bytes),
        (
            valid_clip,
            NpakEntryKind::PropertyAnimation,
            animation(14.0).encode_cooked().unwrap(),
        ),
        (broken_clip, NpakEntryKind::PropertyAnimation, vec![0xFF]),
    ]));
    {
        let world = app.world_mut().unwrap();
        world.insert_resource(ReadyEvents::default());
        world.add_observer(
            |ready: On<PrefabReady>, mut events: bevy_ecs::prelude::ResMut<ReadyEvents>| {
                events.0.push(*ready.event());
            },
        );
        let mut cursor = world
            .resource::<Messages<SceneEvent>>()
            .get_cursor_current();
        world
            .commands()
            .instantiate_prefab(valid_prefab, PrefabInstantiateOptions::default());
        world
            .commands()
            .instantiate_prefab(broken_prefab, PrefabInstantiateOptions::default());
        world.flush();

        let ready = &world.resource::<ReadyEvents>().0;
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].prefab, valid_prefab);
        let failures: Vec<_> = cursor
            .read(world.resource::<Messages<SceneEvent>>())
            .filter_map(|event| match event {
                SceneEvent::Failed {
                    scene_id, message, ..
                } => Some((*scene_id, message.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, broken_prefab);
    }

    app.step_fixed(STEP).unwrap();
    let ready_root = app.world().resource::<ReadyEvents>().0[0].entity;
    assert_eq!(
        app.world()
            .get::<Transform2d>(ready_root)
            .unwrap()
            .translation
            .x,
        14.0
    );
}
