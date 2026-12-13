use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use nara_animation::{BoneSocket, BoneSocketTarget, PosePostProcessPlugin};
use nara_animation::{MeshSkin3d, ModelInstance3d};
use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, Assets, NpakEntryKind, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    load_asset_product_sync,
    model::{
        MeshAsset, MeshAttributes, ModelAsset, ModelNode, ModelPrimitive, ModelSkin, SkeletonAsset,
        SkeletonJoint, VertexSkin,
    },
};
use nara_core::{Affine3A, AssetId, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{ModelScene3d, Render3dCorePlugin};
use nara_scene::spatial::{
    ChildOf, GlobalTransform3d, InheritedVisibility, Spatial3dPlugin, SpatialPlugin, Transform3d,
};

const STEP: Duration = Duration::from_millis(100);
const EPSILON: f32 = 1e-3;

fn tick(app: &mut App) {
    app.update_with_delta(STEP).unwrap();
}

fn spawn(world: &mut World, transform: Transform3d, parent: Option<Entity>) -> Entity {
    let mut entity = world.spawn(transform);
    if let Some(parent) = parent {
        entity.insert(ChildOf(parent));
    }
    entity.id()
}

fn global(world: &World, entity: Entity) -> GlobalTransform3d {
    *world.get::<GlobalTransform3d>(entity).unwrap()
}

fn position(world: &World, entity: Entity) -> Vec3 {
    global(world, entity).translation()
}

fn assert_position(actual: Vec3, expected: Vec3) {
    assert!(
        actual.distance(expected) < EPSILON,
        "actual {actual:?}, expected {expected:?}"
    );
}

fn model_socket_app() -> (App, AssetProductRef, ModelAsset) {
    let mut app = App::new();
    // Installing the headless plugin as well must not run pose processing twice.
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Spatial3dPlugin,
        Render3dCorePlugin,
        PosePostProcessPlugin,
    ))
    .unwrap();
    let asset: AssetId = "0193f601-2100-7000-8000-000000000020".parse().unwrap();
    let model_ref = AssetProductRef::primary(asset);
    let mesh_ref = AssetProductRef::named(asset, "mesh").unwrap();
    let rig_ref = AssetProductRef::named(asset, "rig").unwrap();
    let model_node = ModelNode {
        id: "0193f601-2100-7000-8000-000000000021".parse().unwrap(),
        name: "ModelGrip".into(),
        parent: None,
        local_transform: Affine3A::from_translation(Vec3::X),
        primitives: vec![
            ModelPrimitive {
                mesh: mesh_ref,
                material: None
            };
            2
        ],
        skin: Some(ModelSkin {
            skeleton: rig_ref,
            joints: vec![0],
        }),
        morph_weights: None,
        camera: None,
        light: None,
    };
    let model = ModelAsset::new(vec![model_node]).unwrap();
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1.0, 0.0, 0.0, 0.0]
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap();
    let rig = SkeletonAsset::new(vec![SkeletonJoint {
        name: "Grip".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        inverse_bind: Affine3A::IDENTITY,
    }])
    .unwrap();
    let products = [
        (
            model_ref,
            NpakEntryKind::Model,
            model.encode_cooked().unwrap(),
        ),
        (mesh_ref, NpakEntryKind::Mesh, mesh.encode_cooked().unwrap()),
        (
            rig_ref,
            NpakEntryKind::Skeleton,
            rig.encode_cooked().unwrap(),
        ),
    ];
    let inputs: Vec<_> = products
        .iter()
        .map(|(id, kind, bytes)| NpakInput::for_product(*id, *kind, bytes, NpakCompression::None))
        .collect();
    let archive = NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    (app, model_ref, model)
}

fn wait_for_model_joint(app: &mut App, root: Entity) -> Entity {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        tick(app);
        if let Some(instance) = app.world().get::<ModelInstance3d>(root) {
            return instance.nodes()[0];
        }
        assert!(Instant::now() < deadline, "model did not hydrate");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn named_socket_resolves_hydrated_model_primitives_and_replaced_joints() {
    let (mut app, model_ref, model) = model_socket_app();
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform3d::from_xyz(2.0, 0.0, 0.0)).id();
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Named {
            skeleton_entity: root.into(),
            bone_name: "Grip".into(),
        }))
        .id();
    tick(&mut app);
    assert!(
        !app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<ModelAsset>(world, model_ref).unwrap();
    world.entity_mut(root).insert(ModelScene3d::new(handle));
    let old_joint = wait_for_model_joint(&mut app, root);
    assert_position(position(app.world(), socket), Vec3::X * 3.0);
    assert!(
        app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
    let world = app.world_mut().unwrap();
    let mut nodes = model.nodes().to_vec();
    nodes[0].local_transform = Affine3A::from_translation(Vec3::Y * 2.0);
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(handle, ModelAsset::new(nodes).unwrap());
    tick(&mut app);
    let new_joint = app.world().get::<ModelInstance3d>(root).unwrap().nodes()[0];
    assert_ne!(old_joint, new_joint);
    assert!(app.world().get_entity(old_joint).is_err());
    assert_position(position(app.world(), socket), Vec3::new(2.0, 2.0, 0.0));
    assert!(
        app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
}

#[test]
fn named_socket_falls_back_to_model_skin_when_the_explicit_joint_is_dead() {
    let (mut app, model_ref, _) = model_socket_app();
    let world = app.world_mut().unwrap();
    let model = load_asset_product_sync::<ModelAsset>(world, model_ref).unwrap();
    let root = world
        .spawn((
            Transform3d::from_xyz(2.0, 1.0, 0.0),
            ModelScene3d::new(model),
        ))
        .id();
    let joint = wait_for_model_joint(&mut app, root);
    let world = app.world_mut().unwrap();
    let removed = spawn(world, Transform3d::IDENTITY, None);
    let skeleton = Arc::new(
        SkeletonAsset::new(vec![SkeletonJoint {
            name: "Grip".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        }])
        .unwrap(),
    );
    world
        .entity_mut(root)
        .insert(MeshSkin3d::new(skeleton, vec![removed]).unwrap());
    world.despawn(removed);
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Named {
            skeleton_entity: root.into(),
            bone_name: "Grip".into(),
        }))
        .id();
    tick(&mut app);
    assert_position(position(app.world(), socket), position(app.world(), joint));
    assert!(
        app.world()
            .get::<InheritedVisibility>(socket)
            .unwrap()
            .get()
    );
}

#[test]
fn named_socket_scopes_duplicate_bone_names_to_the_requested_model_instance() {
    let (mut app, model_ref, _) = model_socket_app();
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<ModelAsset>(world, model_ref).unwrap();
    let root = world
        .spawn((
            Transform3d::from_xyz(2.0, 0.0, 0.0),
            ModelScene3d::new(handle),
        ))
        .id();
    let outer_joint = wait_for_model_joint(&mut app, root);
    let nested = app
        .world_mut()
        .unwrap()
        .spawn((
            ChildOf(outer_joint),
            Transform3d::from_xyz(0.0, 4.0, 0.0),
            ModelScene3d::new(handle),
        ))
        .id();
    let nested_joint = wait_for_model_joint(&mut app, nested);
    let world = app.world_mut().unwrap();
    let sockets = [root, nested].map(|skeleton_entity| {
        world
            .spawn(BoneSocket::new(BoneSocketTarget::Named {
                skeleton_entity: skeleton_entity.into(),
                bone_name: "Grip".into(),
            }))
            .id()
    });
    tick(&mut app);
    for (socket, joint) in sockets.into_iter().zip([outer_joint, nested_joint]) {
        assert_position(position(app.world(), socket), position(app.world(), joint));
        assert!(
            app.world()
                .get::<InheritedVisibility>(socket)
                .unwrap()
                .get()
        );
    }
}
