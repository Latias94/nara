use std::{
    thread,
    time::{Duration, Instant},
};

use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, Assets, NpakEntryKind,
    RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, MeshMorphTarget,
        ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind, ModelLocalAxes, ModelNode,
        ModelPrimitive, ModelSkin, MorphDelta3d, SkeletonAsset, SkeletonJoint, VertexSkin,
        named_animation_product,
    },
};
use nara_core::{Affine3A, AssetId, Color, Mat3, Mat4, Vec3};
use nara_ecs::bevy_ecs::hierarchy::{ChildOf, Children};
use nara_scene::{
    Name,
    animation::{AnimationPlugin, PropertyPlaybackMode},
    components::{MeshCollider3d, ModelScene3dSource},
    spatial::{MorphWeights3d, Spatial3dPlugin, SpatialPlugin},
};

use crate::{Camera3d, Mesh3d, MeshSkin3d, PointLight, Render3dPlugin, StandardMaterial};

use super::*;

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

#[test]
fn model_scene_loads_named_clips_and_shares_meshes_while_scoping_joints_to_each_instance() {
    let (reference, source) = test_model();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Spatial3dPlugin,
        Render3dPlugin,
        AnimationPlugin,
    ))
    .unwrap();
    app.set_asset_source(source).unwrap();
    let world = app.world_mut().unwrap();
    let model = world
        .resource_mut::<AssetServer>()
        .load_product::<ModelAsset>(reference)
        .unwrap();
    let mut request = ModelScene3d::new(model);
    request.overrides.enable_shadows = true;
    request.overrides.collider = Some(MeshColliderMode::Bounds);
    request.overrides.animation_root = Some(ROOT.parse().unwrap());
    let instances = [
        world.spawn(request).id(),
        world
            .spawn(ModelScene3dSource {
                model: reference,
                material: None,
                animation_root: Some(ROOT.into()),
                enable_cameras: false,
                enable_shadows: true,
                collider: "bounds".into(),
            })
            .id(),
    ];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        let world = app.world();
        for entity in instances {
            assert!(
                world.get::<ModelSceneFailure>(entity).is_none(),
                "{:?}",
                world.get::<ModelSceneFailure>(entity)
            );
        }
        if instances
            .iter()
            .all(|&entity| world.get::<ModelInstance3d>(entity).is_some())
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the model instances did not become resident"
        );
        thread::sleep(Duration::from_millis(1));
    }

    let world = app.world();
    let mut cache = Vec::new();
    for entity in instances {
        let instance = world.get::<ModelInstance3d>(entity).unwrap();
        let parent = instance.node(ROOT.parse().unwrap()).unwrap();
        let draw = instance.node(DRAW.parse().unwrap()).unwrap();
        assert_eq!(instance.nodes(), [parent, draw]);
        assert_eq!(instance.animation_root(), parent);
        assert!(world.get::<AnimationTargetEntities>(parent).is_some());
        assert_eq!(
            world.get::<ModelNode3d>(draw),
            Some(&ModelNode3d(DRAW.parse().unwrap()))
        );
        assert_eq!(world.get::<ChildOf>(draw).unwrap().parent(), parent);
        assert_eq!(world.get::<Name>(draw).unwrap().as_str(), "wing");
        assert_eq!(world.get::<MorphWeights3d>(draw).unwrap().weights, [0.75]);
        let clips = world.get::<ModelAnimations>(entity).unwrap();
        let fly = clips.named("Fly").unwrap();
        assert_eq!(clips.clips().collect::<Vec<_>>(), [fly]);
        assert!(clips.named("fly").is_none());
        assert!(
            world
                .resource::<Assets<PropertyAnimationClip>>()
                .get(fly)
                .is_some()
        );

        let children = world.get::<Children>(draw).unwrap();
        let meshes: Vec<_> = children
            .iter()
            .copied()
            .filter(|&child| world.get::<Mesh3d>(child).is_some())
            .collect();
        assert_eq!(meshes.len(), 2);
        assert_ne!(
            world.get::<StandardMaterial>(meshes[0]).unwrap().0,
            world.get::<StandardMaterial>(meshes[1]).unwrap().0
        );
        for mesh in meshes {
            let skin = world.get::<MeshSkin3d>(mesh).unwrap();
            assert_eq!(skin.joints(), [parent, draw]);
            let collision = world.get::<MeshCollider3d>(mesh).unwrap();
            let geometry = &world.get::<Mesh3d>(mesh).unwrap().0;
            assert!(Arc::ptr_eq(&collision.mesh, geometry));
            cache.push(Arc::clone(geometry));
        }
        let camera = children
            .iter()
            .find_map(|&child| world.get::<Camera3d>(child))
            .unwrap();
        assert!(!camera.enabled);
        let viewport = nara_render_core::ViewportRect::new(0, 0, 100, 100).unwrap();
        let mapping = camera.view_mapping(Mat4::IDENTITY, viewport).unwrap();
        let ndc = mapping.project(Vec3::new(2.0, 1.0, -1.0)).unwrap();
        assert_eq!(ndc.truncate(), nara_core::Vec2::ONE);
        let light = children
            .iter()
            .find_map(|&child| world.get::<PointLight>(child))
            .unwrap();
        assert_eq!(light.range, 8.0);
        assert!(light.shadows_enabled);
    }
    assert!(cache.iter().all(|mesh| Arc::ptr_eq(mesh, &cache[0])));
}

#[test]
fn invalid_replacement_preserves_the_live_hierarchy_and_unmount_reclaims_owned_children() {
    let (reference, source) = test_model();
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, Spatial3dPlugin, Render3dPlugin))
        .unwrap();
    app.set_asset_source(source).unwrap();
    let world = app.world_mut().unwrap();
    let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let root = world.spawn_empty().id();
    let external = world.spawn(ChildOf(root)).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let original = world.get::<ModelInstance3d>(root).unwrap().nodes().to_vec();
    let mut bad = world
        .resource::<Assets<ModelAsset>>()
        .get(model)
        .unwrap()
        .nodes()
        .to_vec();
    let shear = Mat3::from_cols(Vec3::X, Vec3::new(1.0, 1.0, 0.0), Vec3::Z);
    bad[1].local_transform = Affine3A::from_mat3(shear);
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model, ModelAsset::new(bad).unwrap());

    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world.get::<ModelInstance3d>(root).unwrap().nodes(),
        original.as_slice()
    );
    assert!(matches!(
        world.get::<ModelSceneFailure>(root),
        Some(ModelSceneFailure(ModelSceneError::LocalTransform(_)))
    ));
    world.entity_mut(root).remove::<ModelScene3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert!(world.get::<ModelInstance3d>(root).is_none());
    assert!(
        original
            .into_iter()
            .all(|entity| world.get_entity(entity).is_err())
    );
    assert!(world.get_entity(external).is_ok());
}
