#![cfg(all(feature = "physics", feature = "interaction"))]
use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, NpakEntryKind, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, MeshMorphTarget,
        ModelAsset, ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind, ModelLocalAxes,
        ModelNode, ModelPrimitive, ModelSkin, MorphDelta3d, SkeletonAsset, SkeletonJoint,
        VertexSkin, named_animation_product,
    },
};
use nara_core::{Affine3A, AssetId, Color, Vec3};
use nara_render_3d::{Camera3d, MeshColliderMode, ModelScene3d, Render3dPlugin};
use nara_scene::{
    animation::{PropertyAnimationClip, PropertyPlaybackMode},
    components::MeshCollider3d,
    spatial::{ChildOf, Spatial3dPlugin, SpatialPlugin, Transform3d},
};
use std::{sync::Arc, time::Duration};
const SOURCE: &str = "0193f601-2100-7000-8000-000000000001";
const ROOT: &str = "0193f601-2100-7000-8000-000000000002";
const DRAW: &str = "0193f601-2100-7000-8000-000000000003";

fn test_model() -> (AssetProductRef, RuntimeAssetSource) {
    let asset: AssetId = SOURCE.parse().unwrap();
    let model = AssetProductRef::primary(asset);
    let mesh = AssetProductRef::named(asset, "mesh").unwrap();
    let material_a = AssetProductRef::named(asset, "material-a").unwrap();
    let material_b = AssetProductRef::named(asset, "material-b").unwrap();
    let skeleton = AssetProductRef::named(asset, "skeleton").unwrap();
    let animation = named_animation_product(asset, "Fly").unwrap();
    let axes = ModelLocalAxes {
        right: Vec3::Z,
        up: Vec3::Y,
        forward: Vec3::X,
    };
    let skin = ModelSkin {
        skeleton,
        joints: vec![0, 1],
    };
    let scene = ModelAsset::with_animations(
        vec![
            ModelNode {
                id: ROOT.parse().unwrap(),
                name: "parent".into(),
                parent: None,
                local_transform: Affine3A::from_translation(Vec3::X),
                primitives: vec![],
                skin: None,
                morph_weights: None,
                camera: None,
                light: None,
            },
            ModelNode {
                id: DRAW.parse().unwrap(),
                name: "wing".into(),
                parent: Some(0),
                local_transform: Affine3A::from_scale(Vec3::new(-2.0, 1.0, 1.0)),
                primitives: vec![
                    ModelPrimitive {
                        mesh,
                        material: Some(material_a),
                    },
                    ModelPrimitive {
                        mesh,
                        material: Some(material_b),
                    },
                ],
                skin: Some(skin),
                morph_weights: Some(vec![0.75]),
                camera: Some(ModelCamera {
                    name: Some("observer".into()),
                    local_axes: axes,
                    projection: ModelCameraProjection::Orthographic {
                        half_width: 2.0,
                        half_height: 1.0,
                        near: 0.1,
                        far: 30.0,
                    },
                }),
                light: Some(ModelLight {
                    name: None,
                    local_axes: axes,
                    color: Vec3::ONE,
                    intensity: 4.0,
                    kind: ModelLightKind::Point { range: Some(8.0) },
                }),
            },
        ],
        vec![animation],
    )
    .unwrap();
    let vertices = [Vec3::ZERO, Vec3::X, Vec3::Y].to_vec();
    let primitive = MeshAsset::new(
        vertices,
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [1, 0, 0, 0],
                    weights: [1.0, 0.0, 0.0, 0.0]
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap()
    .with_morph_targets(
        vec![MeshMorphTarget {
            positions: Some(MorphDelta3d::Dense(vec![Vec3::Z; 3])),
            ..Default::default()
        }],
        vec![0.0],
    )
    .unwrap();
    let joint = |name: &str, parent| SkeletonJoint {
        name: name.into(),
        parent,
        local_transform: Affine3A::IDENTITY,
        inverse_bind: Affine3A::IDENTITY,
    };
    let rig = SkeletonAsset::new(vec![joint("body", None), joint("wing", Some(0))]).unwrap();
    let solid = |color| {
        Material3dAsset::new(Material3dDescriptor {
            base_color: color,
            ..Default::default()
        })
        .unwrap()
    };
    let clip = PropertyAnimationClip::new(
        Duration::from_secs(1),
        PropertyPlaybackMode::Once,
        Vec::new(),
        Vec::new(),
    )
    .unwrap();
    let products = [
        (model, NpakEntryKind::Model, scene.encode_cooked().unwrap()),
        (
            mesh,
            NpakEntryKind::Mesh,
            primitive.encode_cooked().unwrap(),
        ),
        (
            material_a,
            NpakEntryKind::Material3d,
            solid(Color::WHITE).encode_cooked().unwrap(),
        ),
        (
            material_b,
            NpakEntryKind::Material3d,
            solid(Color::BLACK).encode_cooked().unwrap(),
        ),
        (
            skeleton,
            NpakEntryKind::Skeleton,
            rig.encode_cooked().unwrap(),
        ),
        (
            animation,
            NpakEntryKind::PropertyAnimation,
            clip.encode_cooked().unwrap(),
        ),
    ];
    let inputs = products
        .iter()
        .map(|(id, kind, bytes)| NpakInput::for_product(*id, *kind, bytes, NpakCompression::None))
        .collect::<Vec<_>>();
    let archive = NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap();
    (
        model,
        RuntimeAssetSource::from_npak_archive(Arc::new(archive)),
    )
}

fn model_app(source: RuntimeAssetSource) -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Spatial3dPlugin, Render3dPlugin))
        .unwrap();
    app.set_asset_source(source).unwrap();
    app
}

#[cfg(all(feature = "physics", feature = "interaction"))]
#[test]
fn spring_arm_excludes_model_primitives_and_the_owning_capsule_but_hits_the_scene_wall() {
    use nara_app::FixedTime;
    use nara_input::InputPlugin;
    use nara_physics3d::{Collider3d, Physics3dPlugin, PhysicsPose3d, PhysicsWorld3d};

    use nara_gameplay_3d::{CameraRig3dPlugin, CameraTarget3d, SpringArmCollision3d};

    use nara_render_data::{SpringArm3d, SpringArmSweep3d};
    let (reference, source) = test_model();
    let mut app = model_app(source);
    app.add_plugins((InputPlugin, Physics3dPlugin, CameraRig3dPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let level = world.spawn(Transform3d::IDENTITY).id();
    let player = world
        .spawn((
            ChildOf(level),
            Collider3d::CapsuleY {
                half_height: 0.5,
                radius: 0.3,
            },
        ))
        .id();
    let target = world.spawn(ChildOf(player)).id();
    let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let mut scene = ModelScene3d::new(model);
    scene.overrides.collider = Some(MeshColliderMode::Bounds);
    scene.instantiate(world, target).unwrap();

    world.spawn((
        ChildOf(level),
        Transform3d::from_translation(Vec3::Z * 3.0),
        Collider3d::Cuboid {
            half_extents: Vec3::new(1.0, 1.0, 0.25),
        },
    ));
    let pivot = Vec3::Y * 0.25;
    let mut arm = SpringArm3d::new(Vec3::Z * 6.0).with_pivot_offset(pivot);
    arm.collision = Some(SpringArmSweep3d::default());
    let camera = world
        .spawn((
            Camera3d::default(),
            arm,
            CameraTarget3d(target),
            SpringArmCollision3d {
                exclude_root: Some(player),
                ..Default::default()
            },
        ))
        .id();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let world = app.world();
    let overlaps = world
        .resource::<PhysicsWorld3d>()
        .overlap_shape(
            &Collider3d::Sphere { radius: 0.25 },
            PhysicsPose3d::new(pivot, nara_core::Quat::IDENTITY),
            Default::default(),
        )
        .unwrap();
    assert!(overlaps.contains(&player));
    assert!(
        overlaps
            .iter()
            .any(|&entity| world.get::<MeshCollider3d>(entity).is_some())
    );
    let pose = world.get::<Transform3d>(camera).unwrap();
    assert!(pose.translation.abs_diff_eq(pivot + Vec3::Z * 2.45, 1e-4));

    // Explicitly excluding only the capsule allows the model primitive to block the arm.
    let world = app.world_mut().unwrap();
    world
        .get_mut::<SpringArmCollision3d>(camera)
        .unwrap()
        .filter
        .exclude = Some(player);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world().get::<Transform3d>(camera).unwrap().translation,
        pivot
    );
}
