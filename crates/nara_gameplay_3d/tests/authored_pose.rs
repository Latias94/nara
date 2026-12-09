use std::time::Duration;

use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{AssetId, EntityUuid, Vec3};
use nara_ecs::{Entity, World};
use nara_gameplay_3d::{
    BoneSocket, BoneSocketTarget, LookAtIk3d, PosePostProcessPlugin, TwoBoneIk3d,
};
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog};
use nara_render_data::{RenderDataPlugin, builtin_render_data_schemas};
use nara_scene::{
    Name, PrefabAsset, PrefabInstantiateOptions, PrefabSpawnOutcome, ScenePlugin,
    authoring::{SceneDocument, SceneEntity},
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
    let tip = named(app.world(), &instances[0], "Tip");
    let socket = named(app.world(), &instances[0], "Socket");
    app.world_mut().unwrap().despawn(tip);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world().get::<Visibility>(socket),
        Some(&Visibility::Hidden)
    );
    let other = named(app.world(), &instances[1], "Socket");
    assert!(position(app.world(), other).abs_diff_eq(offsets[1] + Vec3::new(1.0, 1.0, 0.0), 1e-4));
}
