use std::{
    collections::BTreeMap,
    thread,
    time::{Duration, Instant},
};

use nara_animation::{AnimationPlugin, PropertyPlaybackMode};
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, Assets, NpakEntryKind,
    RuntimeAssetMode, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
    image::{ImageAsset, ImageAssetLoader, ImageColorSpace, ImageExtent, ImageFormat},
    model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, MeshMorphTarget,
        ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind, ModelLocalAxes, ModelNode,
        ModelPrimitive, ModelSkin, MorphDelta3d, SkeletonAsset, SkeletonJoint, TextureBinding3d,
        VertexSkin, named_animation_product,
    },
};
use nara_core::{Affine3A, AssetId, Color, Mat4, Vec3, vfs::MemoryAssetSource};
use nara_ecs::{
    DetectChanges,
    bevy_ecs::hierarchy::{ChildOf, Children},
};
use nara_scene::{
    Name,
    components::{MeshCollider3d, ModelScene3dSource},
    spatial::{MorphWeights3d, Spatial3dPlugin, SpatialPlugin},
};

use crate::{Camera3d, Mesh3d, PointLight, Render3dCorePlugin, StandardMaterial};
use nara_animation::MeshSkin3d;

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

#[test]
fn model_scene_loads_named_clips_and_shares_meshes_while_scoping_joints_to_each_instance() {
    let (reference, source) = test_model();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Spatial3dPlugin,
        Render3dCorePlugin,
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
            assert!(Arc::ptr_eq(
                &collision.mesh,
                geometry.inline_asset().unwrap()
            ));
            cache.push(Arc::clone(geometry.inline_asset().unwrap()));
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
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Spatial3dPlugin,
        Render3dCorePlugin,
    ))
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
    bad[1].skin.as_mut().unwrap().joints.pop();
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
        Some(ModelSceneFailure(ModelSceneError::Skin(
            nara_animation::MeshSkinError::JointCount {
                expected: 2,
                actual: 1
            }
        )))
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

#[test]
fn externally_attached_model_table_preserves_self_and_foreign_entities() {
    let mut world = World::new();
    let root = world.spawn_empty().id();
    let foreign = world.spawn_empty().id();
    let id: EntityUuid = ROOT.parse().unwrap();
    let bindings = BTreeMap::from([(id, foreign)]);
    world.entity_mut(root).insert((
        ModelInstance3d::new(
            vec![foreign, root],
            vec![foreign],
            Vec::new(),
            bindings.clone(),
            root,
        ),
        AnimationTargetEntities::new(bindings),
    ));

    refresh(&mut world);

    assert!(world.get_entity(root).is_ok());
    assert!(world.get_entity(foreign).is_ok());
    let instance = world.get::<ModelInstance3d>(root).unwrap();
    assert_eq!(instance.roots(), [foreign, root]);
    assert_eq!(instance.node(id), Some(foreign));
    assert!(world.get::<AnimationTargetEntities>(root).is_some());
}

#[test]
fn detaching_a_model_retires_its_hierarchy_even_without_the_query_table() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    let world = app.world_mut().unwrap();
    let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let root = world.spawn_empty().id();
    let external = world.spawn(ChildOf(root)).id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let original: Vec<_> = world
        .get::<ModelInstance3d>(root)
        .unwrap()
        .skin_entities()
        .collect();
    assert!(world.get::<AnimationTargetEntities>(root).is_some());
    assert!(world.get::<ModelAnimations>(root).is_some());
    world
        .entity_mut(root)
        .remove::<(ModelInstance3d, ModelScene3d, Attempt)>();

    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    assert!(world.get_entity(root).is_ok());
    assert!(world.get_entity(external).is_ok());
    assert!(world.get::<AnimationTargetEntities>(root).is_none());
    assert!(world.get::<ModelAnimations>(root).is_none());
    assert!(
        original
            .iter()
            .all(|&entity| world.get_entity(entity).is_err())
    );
}

#[test]
fn republishing_and_detaching_models_ignore_replaced_query_tables() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    let world = app.world_mut().unwrap();
    let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let root = world.spawn_empty().id();
    let foreign = world.spawn_empty().id();
    let id: EntityUuid = ROOT.parse().unwrap();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let original: Vec<_> = world
        .get::<ModelInstance3d>(root)
        .unwrap()
        .skin_entities()
        .collect();
    assert!(world.get::<AnimationTargetEntities>(root).is_some());
    let bindings = BTreeMap::from([(id, foreign)]);
    world.entity_mut(root).insert(ModelInstance3d::new(
        vec![foreign],
        vec![foreign],
        Vec::new(),
        bindings.clone(),
        foreign,
    ));

    let mut request = ModelScene3d::new(model);
    request.overrides.animation_root = Some(id);
    request.instantiate(world, root).unwrap();

    assert!(world.get_entity(foreign).is_ok());
    assert!(
        original
            .iter()
            .all(|&entity| world.get_entity(entity).is_err())
    );
    assert!(world.get::<AnimationTargetEntities>(root).is_none());
    let instance = world.get::<ModelInstance3d>(root).unwrap();
    let animation_root = instance.node(id).unwrap();
    assert_eq!(instance.animation_root(), animation_root);
    assert!(
        world
            .get::<AnimationTargetEntities>(animation_root)
            .is_some()
    );
    let replacement: Vec<_> = instance.skin_entities().collect();
    world
        .entity_mut(root)
        .insert((
            ModelInstance3d::new(
                vec![foreign],
                vec![foreign],
                Vec::new(),
                bindings.clone(),
                root,
            ),
            AnimationTargetEntities::new(bindings),
        ))
        .remove::<ModelScene3d>();

    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    assert!(world.get_entity(root).is_ok());
    assert!(world.get_entity(foreign).is_ok());
    assert!(world.get::<ModelInstance3d>(root).is_none());
    assert!(world.get::<ModelAnimations>(root).is_none());
    assert!(world.get::<AnimationTargetEntities>(root).is_some());
    assert!(
        replacement
            .iter()
            .all(|&entity| world.get_entity(entity).is_err())
    );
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

fn update_until(app: &mut App, ready: impl Fn(&World) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if ready(app.world()) {
            return;
        }
        assert!(Instant::now() < deadline, "model scene did not settle");
        thread::sleep(Duration::from_millis(1));
    }
}

fn authored_model(model: AssetProductRef, material: Option<AssetProductRef>) -> ModelScene3dSource {
    ModelScene3dSource {
        model,
        material,
        animation_root: None,
        enable_cameras: false,
        enable_shadows: false,
        collider: "none".into(),
    }
}

#[test]
fn deferred_model_requests_all_known_products_before_publishing_any_children() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    let root = {
        let world = app.world_mut().unwrap();
        let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
        let root = world.spawn(ModelScene3d::new(model)).id();
        refresh(world);

        let server = world.resource::<AssetServer>();
        for (link, kind) in world
            .resource::<Assets<ModelAsset>>()
            .get(model)
            .unwrap()
            .dependencies()
        {
            let id = match kind {
                NpakEntryKind::Mesh => server.get_product_handle::<MeshAsset>(link).unwrap().id(),
                NpakEntryKind::Skeleton => server
                    .get_product_handle::<SkeletonAsset>(link)
                    .unwrap()
                    .id(),
                NpakEntryKind::Material3d => server
                    .get_product_handle::<Material3dAsset>(link)
                    .unwrap()
                    .id(),
                NpakEntryKind::PropertyAnimation => server
                    .get_product_handle::<PropertyAnimationClip>(link)
                    .unwrap()
                    .id(),
                _ => panic!("unexpected model dependency {kind:?}"),
            };
            assert!(
                world
                    .resource::<nara_asset::AssetStates>()
                    .state(id)
                    .is_none()
            );
        }
        assert!(world.get::<ModelInstance3d>(root).is_none());
        assert!(world.get::<ModelSceneFailure>(root).is_none());
        root
    };
    update_until(&mut app, |world| {
        world.get::<ModelInstance3d>(root).is_some()
    });
}

#[test]
fn a_cold_child_mesh_wakes_the_model_snapshot_when_resident() {
    use nara_asset::{
        AssetLoadError, AssetStates, LoadState, RuntimeAssetBackend, RuntimeAssetPayload,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    struct StagedMesh {
        source: RuntimeAssetSource,
        mesh: AssetProductRef,
        prefetched: Arc<AtomicBool>,
    }

    impl RuntimeAssetBackend for StagedMesh {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            id: AssetId,
            kind: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            self.source.backend().read_asset(id, kind)
        }

        fn read_product(
            &self,
            reference: AssetProductRef,
            kind: Option<NpakEntryKind>,
        ) -> Result<RuntimeAssetPayload, AssetLoadError> {
            self.probe_resident(reference, kind)?;
            self.source.backend().read_product(reference, kind)
        }

        fn probe_resident(
            &self,
            reference: AssetProductRef,
            kind: Option<NpakEntryKind>,
        ) -> Result<(), AssetLoadError> {
            if reference == self.mesh && !self.prefetched.load(Ordering::Relaxed) {
                return Err(AssetLoadError::NotResident { reference });
            }
            self.source.backend().probe_resident(reference, kind)
        }
    }

    let (reference, source) = test_model();
    let mesh = AssetProductRef::named(reference.source_id(), "mesh").unwrap();
    let prefetched = Arc::new(AtomicBool::new(false));
    let mut app = model_app(RuntimeAssetSource::new(StagedMesh {
        source,
        mesh,
        prefetched: prefetched.clone(),
    }));
    let world = app.world_mut().unwrap();
    let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let entity = world.spawn(ModelScene3d::new(model)).id();
    update_until(&mut app, |world| {
        let Some(handle) = world
            .resource::<AssetServer>()
            .get_product_handle::<MeshAsset>(mesh)
        else {
            return false;
        };
        world
            .resource::<AssetStates>()
            .state(handle.id())
            .is_some_and(|state| state.load_state() == &LoadState::NotResident { reference: mesh })
    });
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().get::<ModelInstance3d>(entity).is_none());
        assert!(app.world().get::<ModelSceneFailure>(entity).is_none());
    }

    prefetched.store(true, Ordering::Relaxed);
    update_until(&mut app, |world| {
        world.get::<ModelInstance3d>(entity).is_some()
    });
    assert!(app.world().get::<ModelSceneFailure>(entity).is_none());
}

#[test]
fn pending_override_waits_and_recovers_from_failure_and_direct_asset_edits() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    let (root, original, material) = {
        let world = app.world_mut().unwrap();
        let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
        let root = world.spawn_empty().id();
        ModelScene3d::new(model).instantiate(world, root).unwrap();
        let original = world.get::<ModelInstance3d>(root).unwrap().nodes().to_vec();
        let missing = AssetProductRef::named(reference.source_id(), "missing-override").unwrap();
        let material = world
            .resource_mut::<AssetServer>()
            .load_product::<Material3dAsset>(missing)
            .unwrap();
        world
            .get_mut::<ModelScene3d>(root)
            .unwrap()
            .overrides
            .material = Some(material);
        refresh(world);
        assert!(world.get::<ModelSceneFailure>(root).is_none());
        assert_eq!(
            world.get::<ModelInstance3d>(root).unwrap().nodes(),
            original
        );
        (root, original, material)
    };
    update_until(&mut app, |world| {
        world.get::<ModelSceneFailure>(root).is_some()
    });
    let world = app.world_mut().unwrap();
    assert!(matches!(world.get::<ModelSceneFailure>(root),
        Some(ModelSceneFailure(ModelSceneError::FailedProduct { id, .. })) if *id == material.id()
    ));
    assert_eq!(
        world.get::<ModelInstance3d>(root).unwrap().nodes(),
        original
    );

    let solid = |base_color| {
        Material3dAsset::new(Material3dDescriptor {
            base_color,
            ..Default::default()
        })
        .unwrap()
    };
    world
        .resource_mut::<Assets<Material3dAsset>>()
        .insert(material, solid(Color::BLACK));
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.get::<ModelSceneFailure>(root).is_none());
    let read_materials = |world: &World| {
        let draw = world
            .get::<ModelInstance3d>(root)
            .unwrap()
            .node(DRAW.parse().unwrap())
            .unwrap();
        world
            .get::<Children>(draw)
            .unwrap()
            .iter()
            .filter_map(|&child| world.get::<StandardMaterial>(child))
            .map(|material| material.0.inline_asset().unwrap().descriptor().base_color)
            .collect::<Vec<_>>()
    };
    assert_eq!(read_materials(world), [Color::BLACK; 2]);
    *world
        .resource_mut::<Assets<Material3dAsset>>()
        .get_mut(material)
        .unwrap() = solid(Color::WHITE);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(read_materials(app.world()), [Color::WHITE; 2]);
}

fn textured_override(world: &mut World, image: AssetProductRef) -> Handle<Material3dAsset> {
    let material = world
        .resource_mut::<AssetServer>()
        .reserve_anonymous::<Material3dAsset>()
        .unwrap();
    world.resource_mut::<Assets<Material3dAsset>>().insert(
        material,
        Material3dAsset::new(Material3dDescriptor {
            base_color_texture: Some(TextureBinding3d {
                texture: image.into(),
                sampler: Default::default(),
                uv_set: Default::default(),
                uv_transform: Default::default(),
            }),
            ..Default::default()
        })
        .unwrap(),
    );
    material
}

#[test]
fn replacing_a_resident_material_image_preserves_model_nodes_and_live_components() {
    #[derive(Component, Debug, PartialEq)]
    struct Health(u32);

    let (reference, source) = test_model();
    let mut app = model_app(source);
    app.register_asset_loader(ImageAssetLoader).unwrap();
    let pixel = |rgba: [u8; 4]| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            rgba.to_vec(),
        )
        .unwrap()
    };

    let world = app.world_mut().unwrap();
    let image_ref = AssetProductRef::named(reference.source_id(), "albedo").unwrap();
    let image = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(image_ref)
        .unwrap();
    let original = pixel([255, 255, 255, 255]);
    let original_hash = original.content_hash();
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(image, original);
    let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let mut request = ModelScene3d::new(model);
    request.overrides.material = Some(textured_override(world, image_ref));
    let root = world.spawn(request).id();
    update_until(&mut app, |world| {
        world.get::<ModelInstance3d>(root).is_some()
    });

    let world = app.world_mut().unwrap();
    let instance = world.get::<ModelInstance3d>(root).unwrap();
    let nodes = instance.nodes().to_vec();
    let wing = instance.node(DRAW.parse().unwrap()).unwrap();
    world.entity_mut(wing).insert(Health(7));
    world.get_mut::<Transform3d>(wing).unwrap().translation = Vec3::Y;
    world.get_mut::<MorphWeights3d>(wing).unwrap().weights[0] = 0.25;
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(image, pixel([0, 0, 0, 255]));
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    assert_ne!(
        crate::resolve_image_product(world, image_ref)
            .unwrap()
            .content_hash(),
        original_hash
    );
    assert!(world.get::<ModelSceneFailure>(root).is_none());
    assert_eq!(world.get::<ModelInstance3d>(root).unwrap().nodes(), nodes);
    assert_eq!(world.get::<Health>(wing), Some(&Health(7)));
    assert_eq!(world.get::<Transform3d>(wing).unwrap().translation, Vec3::Y);
    assert_eq!(world.get::<MorphWeights3d>(wing).unwrap().weights, [0.25]);
}

#[test]
fn a_missing_material_image_reports_failure_without_replacing_the_live_instance() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    app.register_asset_loader(ImageAssetLoader).unwrap();
    let (root, original, image) = {
        let world = app.world_mut().unwrap();
        let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
        let root = world.spawn_empty().id();
        ModelScene3d::new(model).instantiate(world, root).unwrap();
        let original = world.get::<ModelInstance3d>(root).unwrap().nodes().to_vec();
        let image = AssetProductRef::named(reference.source_id(), "missing-image").unwrap();
        let material = textured_override(world, image);
        world
            .get_mut::<ModelScene3d>(root)
            .unwrap()
            .overrides
            .material = Some(material);
        refresh(world);
        assert!(world.get::<ModelSceneFailure>(root).is_none());
        let image = world
            .resource::<AssetServer>()
            .get_product_handle::<ImageAsset>(image)
            .unwrap();
        (root, original, image)
    };
    update_until(&mut app, |world| {
        world.get::<ModelSceneFailure>(root).is_some()
    });
    let world = app.world_mut().unwrap();
    assert!(matches!(world.get::<ModelSceneFailure>(root),
        Some(ModelSceneFailure(ModelSceneError::FailedProduct { id, .. })) if *id == image.id()
    ));
    assert_eq!(
        world.get::<ModelInstance3d>(root).unwrap().nodes(),
        original
    );
    world.resource_mut::<Assets<ImageAsset>>().insert(
        image,
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![255; 4],
        )
        .unwrap(),
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<ModelSceneFailure>(root).is_none());
    assert_ne!(
        app.world().get::<ModelInstance3d>(root).unwrap().nodes(),
        original
    );
}

#[test]
fn model_failure_is_stable_until_detach_or_a_new_mount() {
    let (reference, source) = test_model();
    let empty = RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, MemoryAssetSource::new());
    let mut app = model_app(empty);
    let world = app.world_mut().unwrap();
    let model = world
        .resource_mut::<AssetServer>()
        .load_product::<ModelAsset>(reference)
        .unwrap();
    let direct = world.spawn(ModelScene3d::new(model)).id();
    let authored = world.spawn(authored_model(reference, None)).id();
    update_until(&mut app, |world| {
        [direct, authored].into_iter().all(|root| {
        matches!(world.get::<ModelSceneFailure>(root),
            Some(ModelSceneFailure(ModelSceneError::FailedModel { id, .. })) if *id == model.id()
        )
    })
    });
    let failure_tick = |world: &World, entity: Entity| {
        world
            .entity(entity)
            .get_ref::<ModelSceneFailure>()
            .unwrap()
            .last_changed()
    };
    let before = [direct, authored].map(|root| failure_tick(app.world(), root));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        [direct, authored].map(|root| failure_tick(app.world(), root)),
        before
    );

    let world = app.world_mut().unwrap();
    world.entity_mut(direct).remove::<(ModelScene3d, Attempt)>();
    nara_asset::set_runtime_asset_source(world, source).unwrap();
    update_until(&mut app, |world| {
        world.get::<ModelInstance3d>(authored).is_some()
    });
    let world = app.world();
    assert!(world.get::<ModelSceneFailure>(direct).is_none());
    assert!(world.get::<ModelSceneFailure>(authored).is_none());
    assert_eq!(world.get::<ModelScene3d>(authored).unwrap().model, model);
}

#[test]
fn authored_model_requests_both_handles_and_reports_invalid_replacements() {
    let (reference, asset_source) = test_model();
    let mut app = model_app(asset_source);
    let missing = AssetProductRef::named(reference.source_id(), "missing-override").unwrap();
    let world = app.world_mut().unwrap();
    let root = world.spawn(authored_model(reference, Some(missing))).id();
    let external = world.spawn(ChildOf(root)).id();
    source::hydrate(world);
    let request = world.get::<ModelScene3d>(root).unwrap();
    let server = world.resource::<AssetServer>();
    assert_eq!(server.get_product_handle(reference), Some(request.model));
    assert_eq!(
        server.get_product_handle(missing),
        request.overrides.material
    );
    let missing = request.overrides.material.unwrap();
    assert!(world.get::<ModelSceneFailure>(root).is_none());
    update_until(&mut app, |world| {
        world.get::<ModelSceneFailure>(root).is_some()
    });
    let world = app.world_mut().unwrap();
    assert!(matches!(world.get::<ModelSceneFailure>(root),
        Some(ModelSceneFailure(ModelSceneError::FailedProduct { id, .. })) if *id == missing.id()
    ));

    world.get_mut::<ModelScene3dSource>(root).unwrap().material = None;
    update_until(&mut app, |world| {
        world.get::<ModelInstance3d>(root).is_some()
    });
    let world = app.world_mut().unwrap();
    assert!(world.get::<ModelSceneFailure>(root).is_none());
    let original = world.get::<ModelInstance3d>(root).unwrap().nodes().to_vec();
    world.get_mut::<ModelScene3dSource>(root).unwrap().collider = "invalid".into();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(matches!(world.get::<ModelSceneFailure>(root),
        Some(ModelSceneFailure(ModelSceneError::InvalidSource(message))) if message.contains("collider")
    ));
    assert_eq!(
        world.get::<ModelInstance3d>(root).unwrap().nodes(),
        original
    );
    world.get_mut::<ModelScene3dSource>(root).unwrap().collider = "none".into();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.get::<ModelSceneFailure>(root).is_none());
    assert_eq!(
        world.get::<ModelInstance3d>(root).unwrap().nodes(),
        original
    );
    world.entity_mut(root).remove::<ModelScene3dSource>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert!(world.get::<ModelScene3d>(root).is_none());
    assert!(world.get::<ModelSceneFailure>(root).is_none());
    assert!(world.get::<ModelInstance3d>(root).is_none());
    assert!(
        original
            .into_iter()
            .all(|entity| world.get_entity(entity).is_err())
    );
    assert!(world.get_entity(external).is_ok());
}

#[test]
fn authored_request_rejection_is_reported_before_a_runtime_request_exists() {
    let (reference, asset_source) = test_model();
    let material = AssetProductRef::named(reference.source_id(), "material-a").unwrap();
    let mut app = model_app(asset_source);
    let root = app
        .world_mut()
        .unwrap()
        .spawn(authored_model(material, Some(material)))
        .id();

    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.get::<ModelScene3d>(root).is_none());
    assert!(
        world
            .resource::<AssetServer>()
            .get_product_handle::<Material3dAsset>(material)
            .is_some()
    );
    assert!(
        matches!(world.get::<ModelSceneFailure>(root), Some(ModelSceneFailure(
        ModelSceneError::Load(AssetLoadError::Request(nara_asset::AssetError::WrongRuntimeProductKind { reference, .. }))
    )) if *reference == material)
    );

    world.entity_mut(root).remove::<ModelScene3dSource>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().get::<ModelSceneFailure>(root).is_none());
}

#[test]
fn removing_a_source_keeps_a_preexisting_model_request_and_instance() {
    let (reference, asset_source) = test_model();
    let mut app = model_app(asset_source);
    let world = app.world_mut().unwrap();
    let handle = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let root = world.spawn(ModelScene3d::new(handle)).id();
    world
        .entity_mut(root)
        .insert(authored_model(reference, None));
    ModelScene3d::instantiate_authored(world, root).unwrap();
    let nodes = world.get::<ModelInstance3d>(root).unwrap().nodes().to_vec();
    world.entity_mut(root).remove::<ModelScene3dSource>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert_eq!(world.get::<ModelScene3d>(root).unwrap().model, handle);
    assert_eq!(world.get::<ModelInstance3d>(root).unwrap().nodes(), nodes);
}

#[test]
fn authored_effect_edits_keep_live_particles_and_points_and_reload_the_mesh() {
    use std::sync::Arc;

    use crate::vfx::{ParticleEmitter3d, ParticleShape3d, Trail3d};
    use nara_scene::components::{ParticleEmitter3dSource, Trail3dSource};

    let (reference, asset_source) = test_model();
    let mut app = model_app(asset_source);
    let mesh = AssetProductRef::named(reference.source_id(), "mesh").unwrap();
    let world = app.world_mut().unwrap();
    let mesh_handle = nara_asset::load_asset_product_sync::<MeshAsset>(world, mesh).unwrap();
    let root = world
        .spawn((
            ParticleEmitter3d::default(),
            ParticleEmitter3dSource {
                mesh: Some(mesh),
                rate: 0.0,
                ..Default::default()
            },
            Trail3d::default(),
            Trail3dSource::default(),
        ))
        .id();
    let authored = world
        .spawn((ParticleEmitter3dSource::default(), Trail3dSource::default()))
        .id();
    world.get_mut::<ParticleEmitter3d>(root).unwrap().burst(2);
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    let world = app.world_mut().unwrap();
    let ParticleShape3d::Mesh(original) =
        &world.get::<ParticleEmitter3d>(root).unwrap().settings.shape
    else {
        panic!("mesh was not hydrated")
    };
    let original = Arc::clone(original);
    let points = world.get::<Trail3d>(root).unwrap().point_count();
    assert!(points > 0);
    assert_eq!(
        world.get::<ParticleEmitter3d>(root).unwrap().live_count(),
        2
    );
    world
        .resource_mut::<Assets<MeshAsset>>()
        .insert(mesh_handle, original.as_ref().clone());
    crate::authored::hydrate(world);
    let ParticleShape3d::Mesh(mesh) = &world.get::<ParticleEmitter3d>(root).unwrap().settings.shape
    else {
        panic!("mesh was not hydrated")
    };
    assert!(!Arc::ptr_eq(mesh, &original));
    world.get_mut::<ParticleEmitter3dSource>(root).unwrap().drag = 0.5;
    world.get_mut::<Trail3dSource>(root).unwrap().min_distance = 0.1;
    crate::authored::hydrate(world);
    let emitter = world.get::<ParticleEmitter3d>(root).unwrap();
    assert_eq!(emitter.live_count(), 2);
    assert_eq!(emitter.settings.drag, 0.5);
    assert_eq!(world.get::<Trail3d>(root).unwrap().point_count(), points);
    assert_eq!(
        world.get::<Trail3d>(root).unwrap().settings.min_distance,
        0.1
    );
    for entity in [root, authored] {
        world
            .entity_mut(entity)
            .remove::<(ParticleEmitter3dSource, Trail3dSource)>();
    }
    crate::authored::hydrate(world);
    assert!(world.get::<ParticleEmitter3d>(root).is_some());
    assert!(world.get::<Trail3d>(root).is_some());
    assert!(world.get::<ParticleEmitter3d>(authored).is_none());
    assert!(world.get::<Trail3d>(authored).is_none());
}
