use std::{fmt::Debug, time::Duration};

use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{AssetId, EntityUuid, Vec3};
use nara_ecs::{Entity, World};
use nara_gameplay_3d::{
    BoneSocket, BoneSocketTarget, IkPole3d, LookAtIk3d, PoseEntity3d, PosePostProcessPlugin,
    TwoBoneIk3d,
};
use nara_reflect::{
    ComponentRegistryPlugin, ComponentSchemaCatalog, ComponentValue, PostcardField,
    PostcardReference, Schema, SchemaValue,
};
use nara_render_data::{RenderDataPlugin, builtin_render_data_schemas};
use nara_scene::{
    Name, PrefabAsset, PrefabInstantiateOptions, PrefabSpawnOutcome, SceneMember, ScenePlugin,
    authoring::{SceneComponentError, SceneDocument, SceneEntity},
    cook::cook_prefab,
    instantiate_prefab_asset_sync,
    spatial::{GlobalTransform3d, Spatial3dPlugin, Transform3d, Visibility},
};

fn id(index: u32) -> EntityUuid {
    format!("0193f990-1111-7000-8000-{index:012}")
        .parse()
        .unwrap()
}

fn row(index: u32, parent: Option<u32>, name: &str, translation: Vec3) -> SceneEntity {
    let mut row = SceneEntity::new(id(index), name);
    row.parent = parent.map(id);
    row.set(&Transform3d::from_translation(translation))
        .unwrap();
    row
}

fn prefab(asset: AssetId) -> PrefabAsset {
    let mut document = SceneDocument::new("0193f990-1111-7000-8001-000000000001".parse().unwrap());
    let mut root = row(1, None, "Rig", Vec3::ZERO);
    root.set(&TwoBoneIk3d {
        root: id(2).into(),
        mid: id(3).into(),
        tip: id(4).into(),
        target_entity: Some(id(5).into()),
        ..Default::default()
    })
    .unwrap();
    let mut socket = row(6, Some(1), "Socket", Vec3::ZERO);
    socket
        .set(&BoneSocket::new(BoneSocketTarget::Entity(id(4).into())))
        .unwrap();
    let mut look = row(7, Some(1), "Look", Vec3::ZERO);
    look.set(&LookAtIk3d {
        target_entity: Some(id(5).into()),
        ..Default::default()
    })
    .unwrap();
    document.entities = vec![
        root,
        row(2, Some(1), "Shoulder", Vec3::ZERO),
        row(3, Some(2), "Elbow", Vec3::X),
        row(4, Some(3), "Tip", Vec3::X),
        row(5, Some(1), "Target", Vec3::new(1.0, 1.0, 0.0)),
        socket,
        look,
    ];
    let catalog =
        ComponentSchemaCatalog::from_components(builtin_render_data_schemas().unwrap()).unwrap();
    let cooked = cook_prefab(asset, &document, &catalog, |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap();
    PrefabAsset::from_cooked(cooked.bytes).unwrap()
}

fn named(world: &World, instance: &PrefabSpawnOutcome, name: &str) -> Entity {
    instance
        .entities
        .values()
        .copied()
        .find(|&entity| {
            world
                .get::<Name>(entity)
                .is_some_and(|value| value.as_str() == name)
        })
        .unwrap()
}

fn position(world: &World, entity: Entity) -> Vec3 {
    world
        .get::<GlobalTransform3d>(entity)
        .unwrap()
        .translation()
}

#[test]
fn cooked_pose_references_resolve_inside_each_prefab_instance() {
    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        Spatial3dPlugin,
        RenderDataPlugin,
        PosePostProcessPlugin,
    ))
    .unwrap();
    let asset = "0193f990-1111-7000-8002-000000000001".parse().unwrap();
    let prefab = prefab(asset);
    let offsets = [Vec3::new(10.0, 0.0, 0.0), Vec3::new(-5.0, 3.0, 0.0)];
    let instances = offsets.map(|offset| {
        instantiate_prefab_asset_sync(
            app.world_mut().unwrap(),
            asset,
            &prefab,
            PrefabInstantiateOptions::default()
                .with_transform_3d(Transform3d::from_translation(offset)),
        )
        .unwrap()
    });
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    for (instance, offset) in instances.iter().zip(offsets) {
        let world = app.world();
        let target = named(world, instance, "Target");
        let tip = named(world, instance, "Tip");
        let socket = named(world, instance, "Socket");
        let look = named(world, instance, "Look");
        let expected = offset + Vec3::new(1.0, 1.0, 0.0);
        let solver = world.get::<TwoBoneIk3d>(instance.root).unwrap();
        assert_eq!(
            solver.target_entity.unwrap().resolve(world, instance.root),
            Some(target)
        );
        assert_eq!(solver.tip.resolve(world, instance.root), Some(tip));
        assert!(position(world, tip).abs_diff_eq(expected, 1e-4));
        assert!(position(world, socket).abs_diff_eq(expected, 1e-4));
        let forward = world.get::<GlobalTransform3d>(look).unwrap().rotation() * Vec3::NEG_Z;
        assert!(forward.abs_diff_eq((expected - offset).normalize(), 1e-4));
    }
    let first = &instances[0];
    let tip = named(app.world(), first, "Tip");
    let socket = named(app.world(), first, "Socket");
    let other = named(app.world(), &instances[1], "Socket");
    let reference = app.world().get::<TwoBoneIk3d>(first.root).unwrap().tip;
    let live = PoseEntity3d::from(tip);
    let persistent = live.for_persistence(app.world(), first.root).unwrap();
    assert_eq!(persistent, reference);
    assert_pose_round_trip(BoneSocket::new(BoneSocketTarget::Entity(persistent)));
    assert!(
        live.for_persistence(app.world(), instances[1].root)
            .is_err()
    );
    let visibility = app.world().get::<Visibility>(socket).copied();
    for member in [None, Some(SceneMember(instances[1].instance))] {
        let world = app.world_mut().unwrap();
        if let Some(member) = member {
            world.entity_mut(tip).insert(member);
        } else {
            world.entity_mut(tip).remove::<SceneMember>();
        }
        assert_eq!(reference.resolve(world, first.root), None);
        assert_eq!(live.resolve(world, first.root), Some(tip));
        assert!(live.for_persistence(world, first.root).is_err());

        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert_eq!(
            app.world().get::<Visibility>(socket),
            Some(&Visibility::Hidden)
        );
        assert!(position(app.world(), tip).abs_diff_eq(offsets[0] + 2.0 * Vec3::X, 1e-4));
        assert!(
            position(app.world(), other).abs_diff_eq(offsets[1] + Vec3::new(1.0, 1.0, 0.0), 1e-4)
        );

        app.world_mut()
            .unwrap()
            .entity_mut(tip)
            .insert(SceneMember(first.instance));
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        assert_eq!(reference.resolve(app.world(), first.root), Some(tip));
        assert_eq!(app.world().get::<Visibility>(socket).copied(), visibility);
        assert!(
            position(app.world(), socket).abs_diff_eq(offsets[0] + Vec3::new(1.0, 1.0, 0.0), 1e-4)
        );
    }
    app.world_mut().unwrap().despawn(tip);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world().get::<Visibility>(socket),
        Some(&Visibility::Hidden)
    );
    assert!(position(app.world(), other).abs_diff_eq(offsets[1] + Vec3::new(1.0, 1.0, 0.0), 1e-4));
}

fn assert_persistence_rejected<T: Schema + Default>(component: T) {
    let error = component.encode_component().unwrap_err();
    assert!(error.to_string().contains("stable scene UUID"), "{error}");
    assert!(component.encode_postcard().is_err());
    assert!(component.visit_postcard_references(&mut |_| {}).is_err());

    let mut row = SceneEntity::new(id(1), "Pose");
    row.set(&T::default()).unwrap();
    let previous = row.clone();
    assert!(matches!(
        row.set(&component),
        Err(SceneComponentError::Codec(_))
    ));
    assert_eq!(row, previous);
}

#[test]
fn live_only_pose_references_are_rejected_by_persistence_codecs() {
    let mut world = World::new();
    let live = PoseEntity3d::from(world.spawn_empty().id());
    assert!(live.encode().is_err());
    assert!(live.encode_value_postcard().is_err());
    assert!(live.visit_references(&mut |_| {}).is_err());

    let chain = TwoBoneIk3d {
        root: id(2).into(),
        mid: id(3).into(),
        tip: id(4).into(),
        ..Default::default()
    };
    for solver in [
        TwoBoneIk3d {
            root: live,
            ..chain
        },
        TwoBoneIk3d { mid: live, ..chain },
        TwoBoneIk3d { tip: live, ..chain },
        TwoBoneIk3d {
            target_entity: Some(live),
            ..chain
        },
        TwoBoneIk3d {
            pole: Some(IkPole3d::Entity(live)),
            ..chain
        },
    ] {
        assert_persistence_rejected(solver);
    }
    assert_persistence_rejected(LookAtIk3d {
        target_entity: Some(live),
        ..Default::default()
    });
    assert_persistence_rejected(BoneSocket::new(BoneSocketTarget::Entity(live)));
    assert_persistence_rejected(BoneSocket::new(BoneSocketTarget::Named {
        skeleton_entity: live,
        bone_name: "Grip".into(),
    }));
}

fn assert_pose_round_trip<T: Schema + PartialEq + Debug>(component: T) {
    let authored = component.encode_component().unwrap();
    assert_eq!(T::decode_component((&authored).into()).unwrap(), component);
    let schema = T::type_schema().unwrap();
    let mut dynamic_refs = Vec::new();
    let bytes = schema
        .encode_postcard_value_with_references(&authored, |reference| dynamic_refs.push(reference))
        .unwrap();
    assert_eq!(component.encode_postcard().unwrap(), bytes);
    assert_eq!(T::decode_postcard(&bytes).unwrap(), component);
    let mut native_refs = Vec::new();
    component
        .visit_postcard_references(&mut |reference| native_refs.push(reference))
        .unwrap();
    assert_eq!(native_refs, dynamic_refs);

    let mut row = SceneEntity::new(id(1), "Pose");
    row.set(&component).unwrap();
    assert_eq!(row.typed::<T>().unwrap(), Some(component));
}

#[test]
fn pose_codecs_preserve_stable_references_and_unbound_defaults() {
    let uuid = id(2);
    for reference in [PoseEntity3d::default(), PoseEntity3d::from(uuid)] {
        let value = reference.encode().unwrap();
        assert_eq!(
            value,
            ComponentValue::map([(
                "scene",
                reference
                    .scene
                    .map_or(ComponentValue::Null, ComponentValue::EntityReference),
            )])
        );
        assert_eq!(
            PoseEntity3d::decode((&value).into(), "pose").unwrap(),
            reference
        );
        let bytes = reference.encode_value_postcard().unwrap();
        assert_eq!(
            PoseEntity3d::decode_value_postcard(&bytes).unwrap(),
            reference
        );
        let mut references = Vec::new();
        reference
            .visit_references(&mut |reference| references.push(reference))
            .unwrap();
        assert_eq!(
            references,
            reference
                .scene
                .map(PostcardReference::Entity)
                .into_iter()
                .collect::<Vec<_>>()
        );
    }

    assert_pose_round_trip(TwoBoneIk3d::default());
    assert_pose_round_trip(TwoBoneIk3d {
        root: id(2).into(),
        mid: id(3).into(),
        tip: id(4).into(),
        target_entity: Some(id(5).into()),
        pole: Some(IkPole3d::Entity(id(6).into())),
        ..Default::default()
    });
    assert_pose_round_trip(LookAtIk3d::default());
    assert_pose_round_trip(LookAtIk3d {
        target_entity: Some(PoseEntity3d::default()),
        ..Default::default()
    });
    assert_pose_round_trip(LookAtIk3d {
        target_entity: Some(uuid.into()),
        ..Default::default()
    });
    assert_pose_round_trip(BoneSocket::default());
    assert_pose_round_trip(BoneSocket::new(BoneSocketTarget::Entity(uuid.into())));
    assert_pose_round_trip(BoneSocket::new(BoneSocketTarget::Named {
        skeleton_entity: uuid.into(),
        bone_name: "Grip".into(),
    }));
}

#[test]
fn supplied_scene_uuid_encodes_and_scene_field_edits_preserve_live_binding() {
    let mut world = World::new();
    let stable = PoseEntity3d::from(id(2));
    let mut reference = PoseEntity3d::from(world.spawn_empty().id());
    reference.scene = stable.scene;
    assert_eq!(reference.encode().unwrap(), stable.encode().unwrap());
    assert_eq!(
        reference.encode_value_postcard().unwrap(),
        stable.encode_value_postcard().unwrap()
    );

    let mut solver = LookAtIk3d {
        target_entity: Some(reference),
        ..Default::default()
    };
    let path = "target_entity.scene".parse().unwrap();
    solver
        .set_field(&path, ComponentValue::EntityReference(id(3)))
        .unwrap();
    reference.scene = Some(id(3));
    assert_eq!(solver.target_entity, Some(reference));
}
