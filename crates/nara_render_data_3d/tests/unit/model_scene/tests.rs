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
    components::{MeshCollider3d, ModelScene3dSource, PointLight},
    spatial::{MorphWeights3d, SpatialPlugin},
};

use crate::{Mesh3d, StandardMaterial};
use nara_animation::MeshSkin3d;
use nara_app::{Plugin, PluginCategory, PluginDeclaration};

use super::*;

struct ModelSceneTestPlugin;

impl Plugin for ModelSceneTestPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration = PluginDeclaration::new(
            nara_app::PluginId::new("nara.test.model_scene"),
            PluginCategory::Core,
        );
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        install_model_scenes(app)
    }
}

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
        ModelSceneTestPlugin,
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
        thread::yield_now();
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
        let duplicate = ModelAnimations(Arc::from([clips.0[0], clips.0[0]]));
        assert!(duplicate.named("Fly").is_none());
        assert_eq!(duplicate.clips().collect::<Vec<_>>(), [fly, fly]);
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
            .find_map(|&child| world.get::<ModelCamera3d>(child))
            .unwrap();
        assert!(!camera.enabled);
        let viewport = nara_core::ViewportRect::new(0, 0, 100, 100).unwrap();
        let mapping = camera
            .projection
            .view_mapping_for_aspect(Mat4::IDENTITY, viewport, camera.aspect_ratio)
            .unwrap();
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
    app.add_plugins((AssetPlugin, SpatialPlugin, ModelSceneTestPlugin))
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
    app.add_plugins((AssetPlugin, SpatialPlugin, ModelSceneTestPlugin))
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
        thread::yield_now();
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
    let mut events = nara_asset::AssetEvents::new();
    world.resource_scope(
        |world, mut states: nara_ecs::Mut<nara_asset::AssetStates>| {
            world
                .resource_mut::<Assets<ImageAsset>>()
                .commit_loaded(image, original, &mut states, &mut events)
                .unwrap();
        },
    );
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
    world.get_mut::<Transform>(wing).unwrap().translation = Vec3::Y;
    world.get_mut::<MorphWeights3d>(wing).unwrap().weights[0] = 0.25;
    world.resource_scope(
        |world, mut states: nara_ecs::Mut<nara_asset::AssetStates>| {
            world
                .resource_mut::<Assets<ImageAsset>>()
                .commit_loaded(image, pixel([0, 0, 0, 255]), &mut states, &mut events)
                .unwrap();
        },
    );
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
    assert_eq!(world.get::<Transform>(wing).unwrap().translation, Vec3::Y);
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
    assert_eq!(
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
fn root_render_layers_and_shadow_flags_propagate_with_explicit_override_precedence() {
    let (reference, asset_source) = test_model();
    let mut app = model_app(asset_source);
    let mask4 = RenderLayers::from_bits(4);
    let mask8 = RenderLayers::from_bits(8);
    let mask1 = RenderLayers::from_bits(1);

    let root = app
        .world_mut()
        .unwrap()
        .spawn((
            authored_model(reference, None),
            mask4,
            NotShadowCaster,
            NotShadowReceiver,
        ))
        .id();
    // Arbitrary ECS child of a non-model entity must NOT implicitly inherit layers or shadow flags.
    let unrelated_parent = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            mask4,
            NotShadowCaster,
            NotShadowReceiver,
        ))
        .id();
    let unrelated_child = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, ChildOf(unrelated_parent)))
        .id();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::from_millis(16)).unwrap();
        if app.world().get::<ModelInstance3d>(root).is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "model did not instantiate");
        thread::yield_now();
    }

    let draw = app
        .world()
        .get::<ModelInstance3d>(root)
        .unwrap()
        .node(DRAW.parse().unwrap())
        .unwrap();
    let primitives: Vec<_> = app
        .world()
        .get::<Children>(draw)
        .unwrap()
        .iter()
        .copied()
        .filter(|&child| app.world().get::<Mesh3d>(child).is_some())
        .collect();
    assert_eq!(primitives.len(), 2);
    for &primitive in &primitives {
        let entity = app.world().entity(primitive);
        assert_eq!(entity.get::<RenderLayers>().copied(), Some(mask4));
        assert!(entity.contains::<NotShadowCaster>());
        assert!(entity.contains::<NotShadowReceiver>());
    }
    // Model camera & light attachments also receive root RenderLayers (matching lighting bake).
    let world = app.world_mut().unwrap();
    let camera_layers: Vec<_> = world
        .query_filtered::<Option<&RenderLayers>, With<ModelCamera3d>>()
        .iter(world)
        .map(|layers| layers.copied())
        .collect();
    let light_layers: Vec<_> = world
        .query_filtered::<Option<&RenderLayers>, With<PointLight>>()
        .iter(world)
        .map(|layers| layers.copied())
        .collect();
    let camera = world
        .query_filtered::<Entity, With<ModelCamera3d>>()
        .single(world)
        .unwrap();
    assert_eq!(
        world
            .get::<nara_render_data::Camera>(camera)
            .unwrap()
            .render_layers,
        mask4
    );
    assert_eq!(camera_layers, vec![Some(mask4)]);
    assert_eq!(light_layers, vec![Some(mask4)]);

    // Arbitrary ECS child stays unaffected.
    assert!(app.world().get::<RenderLayers>(unrelated_child).is_none());
    assert!(
        !app.world()
            .entity(unrelated_child)
            .contains::<NotShadowCaster>()
    );
    assert!(
        !app.world()
            .entity(unrelated_child)
            .contains::<NotShadowReceiver>()
    );

    // Override the second primitive explicitly: pin to mask8, allow casting shadows, keep receiver.
    let overridden = primitives[1];
    let inherited = primitives[0];
    app.world_mut()
        .unwrap()
        .entity_mut(overridden)
        .insert(mask8)
        .remove::<NotShadowCaster>();

    // Mutate root at runtime: switch layers back to default (mask1) and clear NotShadowCaster.
    app.world_mut()
        .unwrap()
        .entity_mut(root)
        .insert(mask1)
        .remove::<NotShadowCaster>();
    app.update_with_delta(Duration::from_millis(16)).unwrap();

    assert_eq!(
        app.world()
            .get::<nara_render_data::Camera>(camera)
            .unwrap()
            .render_layers,
        mask1
    );
    app.world_mut().unwrap().entity_mut(root).insert(mask4);
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<nara_render_data::Camera>(camera)
            .unwrap()
            .render_layers,
        mask4
    );
    app.world_mut()
        .unwrap()
        .entity_mut(root)
        .remove::<RenderLayers>();
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<nara_render_data::Camera>(camera)
            .unwrap()
            .render_layers,
        RenderLayers::DEFAULT
    );
    app.world_mut()
        .unwrap()
        .get_mut::<nara_render_data::Camera>(camera)
        .unwrap()
        .render_layers = mask8;
    // Un-overridden primitive tracks the root's live changes.
    let inherited_ref = app.world().entity(inherited);
    assert_eq!(
        inherited_ref
            .get::<RenderLayers>()
            .copied()
            .unwrap_or_default(),
        RenderLayers::DEFAULT
    );
    assert!(!inherited_ref.contains::<NotShadowCaster>());
    assert!(inherited_ref.contains::<NotShadowReceiver>());

    // Overridden primitive preserves its explicit RenderLayers override.
    let overridden_ref = app.world().entity(overridden);
    assert_eq!(overridden_ref.get::<RenderLayers>().copied(), Some(mask8));
    assert!(!overridden_ref.contains::<NotShadowCaster>());
    assert!(overridden_ref.contains::<NotShadowReceiver>());

    // Re-adding NotShadowCaster and RenderLayers(mask4) on the root must NOT clobber the override.
    app.world_mut()
        .unwrap()
        .entity_mut(root)
        .insert((mask4, NotShadowCaster))
        .remove::<NotShadowReceiver>();
    app.update_with_delta(Duration::from_millis(16)).unwrap();

    assert_eq!(
        app.world()
            .get::<nara_render_data::Camera>(camera)
            .unwrap()
            .render_layers,
        mask8
    );
    let inherited_ref = app.world().entity(inherited);
    assert_eq!(inherited_ref.get::<RenderLayers>().copied(), Some(mask4));
    assert!(inherited_ref.contains::<NotShadowCaster>());
    assert!(!inherited_ref.contains::<NotShadowReceiver>());

    let overridden_ref = app.world().entity(overridden);
    assert_eq!(overridden_ref.get::<RenderLayers>().copied(), Some(mask8));
    assert!(!overridden_ref.contains::<NotShadowCaster>());
    assert!(!overridden_ref.contains::<NotShadowReceiver>());
}

#[test]
fn rigid_manifest_is_optional_and_manual_groups_win() {
    use crate::{LodGroup3d, LodLevel3d};
    use nara_asset::model::ModelPrimitiveLod;
    let id: AssetId = SOURCE.parse().unwrap();
    let reference = AssetProductRef::primary(id);
    let [base, far] = ["base", "far"].map(|name| AssetProductRef::named(id, name).unwrap());
    let primitive = ModelPrimitive {
        mesh: base,
        material: None,
    };
    let plain = ModelAsset::new(vec![ModelNode {
        id: DRAW.parse().unwrap(),
        name: "Rigid".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: vec![primitive],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    }])
    .unwrap();
    let old = plain.encode_cooked().unwrap();
    assert!(
        primitive
            .lods(&ModelAsset::from_cooked(&old).unwrap())
            .is_empty()
    );
    let levels = vec![
        ModelPrimitiveLod {
            mesh: base,
            triangle_count: 2,
            geometric_error: 0.,
            max_distance: Some(5.),
            bounds: None,
        },
        ModelPrimitiveLod {
            mesh: far,
            triangle_count: 1,
            geometric_error: 0.1,
            max_distance: None,
            bounds: None,
        },
    ];
    let mut invalid = levels.clone();
    invalid[1].max_distance = Some(8.);
    assert!(plain.clone().with_primitive_lods(vec![invalid]).is_err());
    let model = plain.with_primitive_lods(vec![levels]).unwrap();
    let bytes = model.encode_cooked().unwrap();
    assert_eq!(ModelAsset::from_cooked(&bytes).unwrap(), model);
    for end in old.len()..bytes.len() {
        assert!(ModelAsset::from_cooked(&bytes[..end]).is_err());
    }
    let quad = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::X + Vec3::Y],
        vec![0, 1, 2, 1, 3, 2],
        MeshAttributes::default(),
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    // The optional far product is deliberately absent from the archive.
    let archive = NpakArchive::from_bytes(
        encode_npak(&[
            NpakInput::for_product(
                reference,
                NpakEntryKind::Model,
                &bytes,
                NpakCompression::None,
            ),
            NpakInput::for_product(base, NpakEntryKind::Mesh, &quad, NpakCompression::None),
        ])
        .unwrap(),
    )
    .unwrap();
    let mut app = model_app(RuntimeAssetSource::from_npak_archive(Arc::new(archive)));
    let world = app.world_mut().unwrap();
    let root = world.spawn(authored_model(reference, None)).id();
    let manual = LodGroup3d {
        levels: vec![LodLevel3d {
            mesh: base.into(),
            material: None,
            max_distance: None,
        }],
        hysteresis: 1.,
    };
    let custom = world
        .spawn((authored_model(reference, None), manual.clone()))
        .id();
    for root in [root, custom] {
        ModelScene3d::instantiate_authored(world, root).unwrap();
    }
    let draw = |root| {
        world
            .get::<ModelInstance3d>(root)
            .unwrap()
            .skin_entities()
            .last()
            .unwrap()
    };
    let group = world.get::<LodGroup3d>(draw(root)).unwrap();
    assert_eq!(group.levels.len(), 2);
    assert_eq!(group.levels[0].mesh.product_ref(), Some(base));
    assert_eq!(group.levels[1].mesh.product_ref(), Some(far));
    assert_eq!(group.levels[1].max_distance, None);
    assert_eq!(world.get::<LodGroup3d>(draw(custom)), Some(&manual));
    let child = draw(root);
    world.entity_mut(root).insert(manual.clone());
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().get::<LodGroup3d>(child), Some(&manual));
    app.world_mut()
        .unwrap()
        .entity_mut(root)
        .remove::<LodGroup3d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<LodGroup3d>(child).unwrap().levels.len(),
        2
    );
    let world = app.world_mut().unwrap();
    world.entity_mut(child).insert(manual.clone());
    world.entity_mut(root).insert(LodGroup3d::default());
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
    }
    assert_eq!(app.world().get::<LodGroup3d>(child), Some(&manual));
    let stats = app.world().resource::<Render3dPrepStats>();
    assert_eq!(
        (stats.model_sources_visited, stats.model_sources_rebuilt),
        (0, 0)
    );
}

#[test]
fn robot_reimport_preserves_per_instance_panel_and_external_hand_socket() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    app.register_asset_loader(ImageAssetLoader).unwrap();
    let world = app.world_mut().unwrap();
    let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let original = world
        .resource::<Assets<ModelAsset>>()
        .get(model)
        .unwrap()
        .clone();
    let [a, b] = std::array::from_fn(|_| world.spawn_empty().id());
    let mut request = ModelScene3d::new(model);
    request.overrides.collider = Some(MeshColliderMode::Bounds);
    request.clone().instantiate(world, a).unwrap();
    ModelScene3d::new(model).instantiate(world, b).unwrap();
    let draws = |world: &World, root| {
        world
            .get::<ModelInstance3d>(root)
            .unwrap()
            .skin_entities()
            .collect::<Vec<_>>()
    };
    let robot = draws(world, a);
    let sibling = draws(world, b);
    let hand = robot[1];
    let prop = world.spawn(ChildOf(hand)).id();
    let key = *world.get::<ModelPrimitiveKey>(robot[2]).unwrap();
    let image_ref = AssetProductRef::named(reference.source_id(), "panel").unwrap();
    let image = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(image_ref)
        .unwrap();
    let pixel = |v| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![v; 4],
        )
        .unwrap()
    };
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(image, pixel(255));
    let panel = textured_override(world, image_ref);
    request.overrides.primitive_materials.insert(key, panel);
    world.entity_mut(a).insert(request.clone());
    refresh(world);
    let material = |world: &World, entity| {
        world
            .get::<StandardMaterial>(entity)
            .unwrap()
            .0
            .inline_asset()
            .unwrap()
            .descriptor()
            .clone()
    };
    assert!(material(world, robot[2]).base_color_texture.is_some());
    assert!(material(world, sibling[2]).base_color_texture.is_none());
    assert_eq!(material(world, robot[3]), material(world, sibling[3]));
    assert!(ModelSceneReadiness::get(world, a).physics_ready);
    assert!(!ModelSceneReadiness::get(world, b).physics_ready);
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(image, pixel(42));
    assert!(
        ModelReimportDiff::preview(world, a, &request)
            .unwrap()
            .texture_changes
            .contains(&ProductChange::Resident(image.id()))
    );
    refresh(world);
    let mut desc = material(world, robot[2]);
    desc.roughness = 0.21;
    world
        .resource_mut::<Assets<Material3dAsset>>()
        .insert(panel, Material3dAsset::new(desc.clone()).unwrap());
    refresh(world);
    assert!(
        world
            .get::<ModelReimportDiff>(a)
            .unwrap()
            .material_changes
            .contains(&ProductChange::Resident(panel.id()))
    );
    let clip = world
        .get::<ModelAnimations>(a)
        .unwrap()
        .named("Fly")
        .unwrap();
    world
        .resource_mut::<Assets<PropertyAnimationClip>>()
        .insert(
            clip,
            PropertyAnimationClip::new(
                Duration::from_secs(3),
                PropertyPlaybackMode::Once,
                vec![],
                vec![],
            )
            .unwrap(),
        );
    refresh(world);
    assert!(
        world
            .get::<ModelReimportDiff>(a)
            .unwrap()
            .animation_clip_changes
            .contains(&ProductChange::Resident(clip.id()))
    );
    let mut rows = original.nodes().to_vec();
    rows[1].primitives.swap(0, 1);
    let reordered = ModelAsset::new(rows).unwrap();
    assert!(
        matches!(ModelReimportDiff::between(&original,&reordered).conflicts[0],ReimportConflict::PrimitiveOrder{node,from:1,to:0} if node==key.node)
    );
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model, reordered);
    refresh(world);
    assert!(matches!(
        world.get::<ModelSceneFailure>(a),
        Some(ModelSceneFailure(ModelSceneError::ReimportConflict(_)))
    ));
    let deleted = ModelAsset::new(vec![original.nodes()[0].clone()]).unwrap();
    assert!(
        ModelReimportDiff::between(&original, &deleted)
            .topology_changes
            .contains(&TopologyChange::Removed(key.node))
    );
    let mut bad = original.nodes().to_vec();
    bad[1].skin.as_mut().unwrap().joints.pop();
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model, ModelAsset::new(bad).unwrap());
    refresh(world);
    assert!(matches!(
        world.get::<ModelSceneFailure>(a),
        Some(ModelSceneFailure(ModelSceneError::Skin(_)))
    ));
    assert_eq!(draws(world, a), robot);
    assert_eq!(world.get::<ChildOf>(prop).unwrap().parent(), hand);
    assert_eq!(material(world, robot[2]), desc);
    assert!(world.get::<AnimationTargetEntities>(a).is_some());
    assert!(ModelSceneReadiness::get(world, a).render_ready);
    world.entity_mut(robot[2]).remove::<StandardMaterial>();
    let ready = ModelSceneReadiness::get(world, a);
    assert!(ready.hierarchy_ready && ready.physics_ready && !ready.render_ready);
}

#[test]
fn structural_refresh_remaps_external_children_and_refuses_a_missing_socket() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    let world = app.world_mut().unwrap();
    let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let request = ModelScene3d::new(model);
    let root = world.spawn_empty().id();
    request.clone().instantiate(world, root).unwrap();
    let hand_id = DRAW.parse().unwrap();
    let hand = world
        .get::<ModelInstance3d>(root)
        .unwrap()
        .node(hand_id)
        .unwrap();
    let prop = world.spawn(ChildOf(hand)).id();
    let mut rows = world
        .resource::<Assets<ModelAsset>>()
        .get(model)
        .unwrap()
        .nodes()
        .to_vec();
    rows[1].parent = None;
    let mut duplicate = rows.clone();
    duplicate[0].name = duplicate[1].name.clone();
    let repeated = duplicate[1].primitives[0];
    duplicate[1].primitives.push(repeated);
    let dup = ModelAsset::new(duplicate).unwrap();
    let reparented = ModelAsset::new(rows.clone()).unwrap();
    let conflicts = ModelReimportDiff::between(&reparented, &dup).conflicts;
    assert!(matches!(
        conflicts.as_slice(),
        [
            ReimportConflict::DuplicateNodeName { .. },
            ReimportConflict::DuplicatePrimitive { .. }
        ]
    ));
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model, reparented);
    refresh(world);
    let next = world
        .get::<ModelInstance3d>(root)
        .unwrap()
        .node(hand_id)
        .unwrap();
    assert_ne!(next, hand);
    assert_eq!(world.get::<ChildOf>(prop).unwrap().parent(), next);
    rows.pop();
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model, ModelAsset::new(rows).unwrap());
    let preview = ModelReimportDiff::preview(world, root, &request).unwrap();
    assert!(
        preview
            .conflicts
            .contains(&ReimportConflict::MissingSocket(hand_id))
    );
    refresh(world);
    assert!(
        matches!(world.get::<ModelSceneFailure>(root),Some(ModelSceneFailure(ModelSceneError::ReimportConflict(ReimportConflict::MissingSocket(id)))) if *id==hand_id)
    );
    assert_eq!(world.get::<ChildOf>(prop).unwrap().parent(), next);
    refresh(world);
    assert!(world.get::<ModelSceneFailure>(root).is_some());
    world.entity_mut(prop).remove::<ChildOf>();
    refresh(world);
    assert!(world.get::<ModelSceneFailure>(root).is_none());
    assert!(
        world
            .get::<ModelInstance3d>(root)
            .unwrap()
            .node(hand_id)
            .is_none()
    );
    assert!(world.get_entity(next).is_err());
    assert!(world.get_entity(prop).is_ok());
}

#[test]
fn preexisting_duplicate_primitives_do_not_block_unrelated_node_transform_reimport() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    let world = app.world_mut().unwrap();
    let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let mut base_rows = world
        .resource::<Assets<ModelAsset>>()
        .get(model)
        .unwrap()
        .nodes()
        .to_vec();
    let dup_prim = base_rows[1].primitives[0];
    base_rows[1].primitives = vec![dup_prim, dup_prim];
    let baseline = ModelAsset::new(base_rows.clone()).unwrap();
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model, baseline.clone());
    let root = world.spawn_empty().id();
    ModelScene3d::new(model).instantiate(world, root).unwrap();
    let hand_id = DRAW.parse().unwrap();
    let old_hand = world
        .get::<ModelInstance3d>(root)
        .unwrap()
        .node(hand_id)
        .unwrap();

    base_rows[1].local_transform = Affine3A::from_translation(Vec3::new(0.0, 2.5, 0.0));
    let moved = ModelAsset::new(base_rows).unwrap();
    assert!(
        ModelReimportDiff::between(&baseline, &moved)
            .conflicts
            .is_empty()
    );
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model, moved);
    refresh(world);
    assert!(world.get::<ModelSceneFailure>(root).is_none());
    let new_hand = world
        .get::<ModelInstance3d>(root)
        .unwrap()
        .node(hand_id)
        .unwrap();
    assert_ne!(old_hand, new_hand);
}

#[test]
fn custom_installer_claims_colliders_and_publishes_one_per_primitive() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    assert!(
        app.world()
            .contains_resource::<nara_scene::ModelSceneColliderAuthority>()
    );
    let mut request = authored_model(reference, None);
    request.collider = "bounds".into();
    let root = app.world_mut().unwrap().spawn(request).id();
    update_until(&mut app, |world| {
        ModelSceneReadiness::get(world, root).physics_ready
    });
    let world = app.world_mut().unwrap();
    assert_eq!(world.query::<&MeshCollider3d>().iter(world).count(), 2);
}

#[test]
fn resident_mesh_swap_with_an_unrelated_transform_edit_preserves_override() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    let world = app.world_mut().unwrap();
    let model = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let mut rows = world
        .resource::<Assets<ModelAsset>>()
        .get(model)
        .unwrap()
        .nodes()
        .to_vec();
    rows[1].skin = None;
    rows[1].morph_weights = None;
    let meshes = [1., 2.].map(|size| {
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X * size, Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes::default(),
        )
        .unwrap()
    });
    let handles = [0, 1].map(|slot| {
        let product =
            AssetProductRef::named(reference.source_id(), &format!("mesh/{slot}")).unwrap();
        rows[1].primitives[slot].mesh = product;
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_product::<MeshAsset>(product)
            .unwrap();
        world
            .resource_mut::<Assets<MeshAsset>>()
            .insert(handle, meshes[slot].clone());
        handle
    });
    let panel = nara_asset::load_asset_product_sync::<Material3dAsset>(
        world,
        rows[1].primitives[1].material.unwrap(),
    )
    .unwrap();
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model, ModelAsset::new(rows.clone()).unwrap());
    let mut request = ModelScene3d::new(model);
    let key = ModelPrimitiveKey {
        node: rows[1].id,
        slot: 0,
    };
    request.overrides.primitive_materials.insert(key, panel);
    let root = world.spawn_empty().id();
    request.instantiate(world, root).unwrap();
    let draw = world
        .query::<(Entity, &ModelPrimitiveKey)>()
        .iter(world)
        .find(|(_, k)| **k == key)
        .unwrap()
        .0;
    let old_node = world
        .get::<ModelInstance3d>(root)
        .unwrap()
        .node(key.node)
        .unwrap();
    let material = world
        .get::<StandardMaterial>(draw)
        .unwrap()
        .0
        .inline_asset()
        .unwrap()
        .clone();
    for slot in [0, 1] {
        world
            .resource_mut::<Assets<MeshAsset>>()
            .insert(handles[slot], meshes[1 - slot].clone());
    }
    rows[0].local_transform = Affine3A::from_translation(Vec3::Y);
    world
        .resource_mut::<Assets<ModelAsset>>()
        .insert(model, ModelAsset::new(rows).unwrap());
    refresh(world);
    assert!(
        matches!(world.get::<ModelSceneFailure>(root),Some(ModelSceneFailure(ModelSceneError::ReimportConflict(ReimportConflict::PrimitiveOrder{node,from:1,to:0}))) if *node==key.node)
    );
    assert_eq!(
        world.get::<ModelInstance3d>(root).unwrap().node(key.node),
        Some(old_node)
    );
    assert!(Arc::ptr_eq(
        &material,
        world
            .get::<StandardMaterial>(draw)
            .unwrap()
            .0
            .inline_asset()
            .unwrap()
    ));
    assert_eq!(
        world
            .get::<Mesh3d>(draw)
            .unwrap()
            .0
            .inline_asset()
            .unwrap()
            .as_ref(),
        &meshes[0]
    );
}

#[test]
fn failed_publication_retains_generation_until_request_changes() {
    let (reference, source) = test_model();
    let mut app = model_app(source);
    let world = app.world_mut().unwrap();
    let handle = nara_asset::load_asset_product_sync::<ModelAsset>(world, reference).unwrap();
    let request = ModelScene3d::new(handle);
    let root = world.spawn(request.clone()).id();
    let mut assets = AssetSnapshot::new(world);
    assets
        .resolve(world, &request, LoadMode::Immediate)
        .unwrap();
    let model = PreparedModel::prepare(world, &request).unwrap();
    let mut plan = plan_update(world, root, &model, &request, &assets).unwrap();
    // Force a stale socket mapping after planning, exercising actual spawn and rollback.
    plan.sockets.push((root, SOURCE.parse().unwrap()));
    let assets = Arc::new(assets);
    publish_deferred(
        world,
        root,
        model,
        plan,
        Attempt {
            request,
            assets: assets.clone(),
            failure: None,
        },
    );
    for _ in 0..3 {
        refresh(world);
        assert!(world.get::<ModelSceneFailure>(root).is_some());
        assert!(Arc::ptr_eq(
            &world.get::<Attempt>(root).unwrap().assets,
            &assets
        ));
        assert_eq!(world.query::<&ModelNode3d>().iter(world).count(), 0);
    }
    let mut request = world.get_mut::<ModelScene3d>(root).unwrap();
    request.overrides.enable_shadows = !request.overrides.enable_shadows;
    refresh(world);
    assert!(world.get::<ModelInstance3d>(root).is_some());
    assert!(world.get::<ModelSceneFailure>(root).is_none());
}
