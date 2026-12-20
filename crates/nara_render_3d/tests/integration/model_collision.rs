use nara_animation::{PropertyAnimationClip, PropertyPlaybackMode};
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
use nara_render_3d::{Camera3d, MeshColliderMode, ModelScene3d, Render3dCorePlugin};
use nara_scene::{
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
                    color: nara_core::LinearRgb::WHITE,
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
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Spatial3dPlugin,
        Render3dCorePlugin,
    ))
    .unwrap();
    app.set_asset_source(source).unwrap();
    app
}

#[test]
fn spring_arm_excludes_model_primitives_and_the_owning_capsule_but_hits_the_scene_wall() {
    use nara_app::FixedTime;
    use nara_input::InputPlugin;
    use nara_physics3d::{Collider3d, Physics3dPlugin, PhysicsPose3d, PhysicsWorld3d};

    use nara_camera_rig::{CameraRig3dPlugin, CameraTarget3d, SpringArmCollision3d};

    use nara_camera_rig::{SpringArm3d, SpringArmSweep3d};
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

#[test]
fn headless_physics_and_render_3d_produce_identical_model_colliders_without_duplicates() {
    use nara_app::FixedTime;
    use nara_asset::convex_hull::{ConvexHull3d, ConvexHullSetAsset, convex_collision_kind};
    use nara_core::Quat;
    use nara_physics3d::{
        Collider3d, ModelColliderProvider, Physics3dPlugin, PhysicsPose3d, PhysicsQueryFilter3d,
        PhysicsWorld3d, RigidBody3d,
    };
    use nara_scene::components::{Collider3dSource, ModelScene3dSource};

    let source_id: AssetId = "0193cfee-1971-7000-8000-0000000000aa".parse().unwrap();
    let model_ref = AssetProductRef::primary(source_id);
    let mesh_ref = AssetProductRef::named(source_id, "mesh:wall:0").unwrap();
    let wall_mesh = Collider3d::Cuboid {
        half_extents: Vec3::new(0.4, 0.9, 1.6),
    }
    .triangulate(PhysicsPose3d::new(Vec3::new(0.0, 0.9, 0.0), Quat::IDENTITY))
    .unwrap();
    let wall_indices: Vec<u32> = wall_mesh.triangles.iter().flatten().copied().collect();
    let mesh_asset = MeshAsset::new(
        wall_mesh.vertices.clone(),
        wall_indices.clone(),
        MeshAttributes::default(),
    )
    .unwrap();
    let hull_asset = ConvexHullSetAsset::new(vec![
        ConvexHull3d::new(wall_mesh.vertices, wall_indices).unwrap(),
    ])
    .unwrap();
    let node = ModelNode {
        id: "0193cfee-1971-7000-8000-0000000000ab".parse().unwrap(),
        name: "WallNode".into(),
        parent: None,
        local_transform: Affine3A::from_translation(Vec3::new(0.25, 0.0, 0.0)),
        primitives: vec![ModelPrimitive {
            mesh: mesh_ref,
            material: None,
        }],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    };
    let hull_ref = node.convex_hull_product().unwrap();
    let model_asset = ModelAsset::new(vec![node]).unwrap();
    let model_bytes = model_asset.encode_cooked().unwrap();
    let mesh_bytes = mesh_asset.encode_cooked().unwrap();
    let hull_bytes = hull_asset.encode_cooked();
    let inputs = [
        NpakInput::for_product(
            model_ref,
            NpakEntryKind::Model,
            &model_bytes,
            NpakCompression::None,
        ),
        NpakInput::for_product(
            mesh_ref,
            NpakEntryKind::Mesh,
            &mesh_bytes,
            NpakCompression::None,
        ),
        NpakInput::for_product(
            hull_ref,
            convex_collision_kind(),
            &hull_bytes,
            NpakCompression::None,
        ),
    ];
    let archive = Arc::new(NpakArchive::from_bytes(encode_npak(&inputs).unwrap()).unwrap());

    #[derive(Clone, Copy)]
    enum HostKind {
        HeadlessPhysicsOnly,
        RenderBeforePhysics,
        PhysicsBeforeRender,
    }

    let build_app = |kind: HostKind| {
        let mut app = App::new();
        match kind {
            HostKind::HeadlessPhysicsOnly => {
                app.add_plugins((AssetPlugin, SpatialPlugin, Spatial3dPlugin, Physics3dPlugin))
                    .unwrap();
            }
            HostKind::RenderBeforePhysics => {
                app.add_plugins((
                    AssetPlugin,
                    SpatialPlugin,
                    Spatial3dPlugin,
                    Render3dCorePlugin,
                    Physics3dPlugin,
                ))
                .unwrap();
            }
            HostKind::PhysicsBeforeRender => {
                app.add_plugins((
                    AssetPlugin,
                    SpatialPlugin,
                    Spatial3dPlugin,
                    Physics3dPlugin,
                    Render3dCorePlugin,
                ))
                .unwrap();
            }
        }
        app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::clone(&archive)))
            .unwrap();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::ZERO)
            .unwrap();
        app
    };

    let total_colliders = |physics: &PhysicsWorld3d| {
        physics.colliders().count() + physics.compound_colliders().count()
    };

    let probe = |kind: HostKind, mode: &str| {
        let mut app = build_app(kind);
        let mut results = Vec::new();
        for _cycle in 0..2 {
            let root = if mode == "explicit" {
                app.world_mut()
                    .unwrap()
                    .spawn((
                        Transform3d::from_xyz(0.25, 0.0, 0.0),
                        Collider3dSource {
                            shape: "mesh_trimesh".into(),
                            mesh: Some(mesh_ref),
                            ..Default::default()
                        },
                    ))
                    .id()
            } else {
                app.world_mut()
                    .unwrap()
                    .spawn((
                        Transform3d::IDENTITY,
                        ModelScene3dSource {
                            model: model_ref,
                            material: None,
                            enable_cameras: false,
                            enable_shadows: false,
                            animation_root: None,
                            collider: mode.into(),
                        },
                    ))
                    .id()
            };
            let expected_count = usize::from(mode != "none");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                app.update().unwrap();
                app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
                if expected_count > 0 {
                    if total_colliders(app.world().resource::<PhysicsWorld3d>()) >= expected_count {
                        // Step a couple extra ticks to ensure no delayed duplicate spawns appear.
                        for _ in 0..3 {
                            app.update().unwrap();
                            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
                        }
                        break;
                    }
                } else {
                    for _ in 0..8 {
                        app.update().unwrap();
                        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
                    }
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for colliders in mode={mode}"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            let expected_provider = match kind {
                HostKind::HeadlessPhysicsOnly => ModelColliderProvider::Headless,
                HostKind::RenderBeforePhysics | HostKind::PhysicsBeforeRender => {
                    ModelColliderProvider::External
                }
            };
            assert_eq!(
                *app.world().resource::<ModelColliderProvider>(),
                expected_provider
            );
            let physics = app.world().resource::<PhysicsWorld3d>();
            let count = total_colliders(physics);
            let hits = physics
                .cast_ray_all(
                    Vec3::new(-4.0, 0.9, 0.0),
                    Vec3::X,
                    10.0,
                    PhysicsQueryFilter3d::default(),
                )
                .unwrap();
            let first = hits
                .first()
                .map(|hit| (hit.distance, hit.point, hit.normal));

            // Spawn a touching dynamic sphere against the wall face to assert zero double contacts.
            let probe_ball = app
                .world_mut()
                .unwrap()
                .spawn((
                    RigidBody3d::Dynamic,
                    Collider3d::Sphere { radius: 0.25 },
                    Transform3d::from_xyz(-0.35, 0.9, 0.0),
                ))
                .id();
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let contact_count = app
                .world()
                .resource::<PhysicsWorld3d>()
                .contacts_with(probe_ball)
                .len();
            app.world_mut().unwrap().despawn(probe_ball);
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            assert_eq!(
                contact_count, expected_count,
                "expected single contact without duplicates for mode={mode}"
            );

            results.push((count, hits.len(), first));

            app.world_mut().unwrap().despawn(root);
            for _ in 0..4 {
                app.update().unwrap();
                app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            }
            assert_eq!(
                total_colliders(app.world().resource::<PhysicsWorld3d>()),
                0,
                "leaked collider after unload for mode={mode}"
            );
        }
        assert_eq!(results[0].0, results[1].0);
        assert_eq!(results[0].1, results[1].1);
        results.pop().unwrap()
    };

    for mode in ["none", "bounds", "trimesh", "convex_hull_set", "explicit"] {
        let headless = probe(HostKind::HeadlessPhysicsOnly, mode);
        let render_first = probe(HostKind::RenderBeforePhysics, mode);
        let physics_first = probe(HostKind::PhysicsBeforeRender, mode);

        let expected_count = usize::from(mode != "none");
        assert_eq!(headless.0, expected_count, "mode={mode}");
        assert_eq!(render_first.0, expected_count, "mode={mode}");
        assert_eq!(physics_first.0, expected_count, "mode={mode}");
        // Single ray hit confirms zero duplicate colliders or double contacts.
        assert_eq!(headless.1, expected_count, "mode={mode}");
        assert_eq!(render_first.1, expected_count, "mode={mode}");
        assert_eq!(physics_first.1, expected_count, "mode={mode}");

        for (other_label, other) in [
            ("render_first", render_first),
            ("physics_first", physics_first),
        ] {
            match (headless.2, other.2) {
                (None, None) => {}
                (Some((d0, p0, n0)), Some((d1, p1, n1))) => {
                    assert!(
                        (d0 - d1).abs() < 1e-4,
                        "mode={mode} {other_label}: distance {d0} vs {d1}"
                    );
                    assert!(
                        p0.abs_diff_eq(p1, 1e-4),
                        "mode={mode} {other_label}: point {p0:?} vs {p1:?}"
                    );
                    assert!(
                        n0.abs_diff_eq(n1, 1e-4),
                        "mode={mode} {other_label}: normal {n0:?} vs {n1:?}"
                    );
                }
                pair => panic!("mode={mode} {other_label}: mismatched hits {pair:?}"),
            }
        }
    }
}
