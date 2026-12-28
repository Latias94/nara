use std::{fs, path::Path, sync::Arc, time::Duration};

use nara_animation::{
    KeyframeValue, PropertyAnimationClip, PropertyAnimationLoader, PropertyTrack,
    SkeletalClipAsset, SkeletalClipLoader, register_skeletal_asset_loaders,
};
use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetLoader, AssetMeta, AssetPlugin, AssetProductRef, AssetStates, Assets,
    ImporterRegistry, LoadState, NpakEntryKind, PreparedAsset, RuntimeAssetSource,
    cooked::NpakArchive,
    image::{ImageAsset, ImageAssetLoader, ImageColorSpace, ImageExtent},
    load_asset_product_sync,
    model::{
        Material3dAsset, Material3dAssetLoader, MeshAsset, MeshAssetLoader, MeshTopology,
        ModelAsset, ModelAssetLoader, ModelClipKind, ModelPrimitive, SkeletonAssetLoader,
        register_model_asset_loaders,
    },
    prepare_asset_product,
    watch::{AssetWatcher, ProjectImportWatchPlugin},
};
use nara_cook::{
    check::{CheckOptions, check_project, check_project_with_options},
    delivery::{DeliveryError, DeliveryReport, cook_project},
    process::ProjectTrust,
};
use nara_core::{Color, Quat, Vec3};
use nara_reflect::ComponentRegistryPlugin;
use nara_scene::{
    SceneAssetLoader, SceneDependencyKinds, SceneManager, ScenePlugin,
    components::{Mesh3d, ModelScene3dSource, PointLight, SceneAssetLinks, Transform},
    cooked::CookedScene,
    switch_scene_asset_sync, switch_scene_sync,
};

#[path = "../fixtures/baozi_extended/mod.rs"]
mod extended;
#[path = "../../examples/support/baozi.rs"]
mod fixture;
#[path = "baozi_delivery/reimport.rs"]
mod reimport;

const ALBEDO: [u8; 4] = [219, 94, 43, 255];
const EDITED_ALBEDO: [u8; 4] = [35, 148, 222, 255];
const EDITED_DIFFUSE: [f32; 3] = [0.125, 0.375, 0.875];
const EDITED_LIFT_Y: f32 = 1.25;
const MIDPOINT: Duration = Duration::from_millis(500);

#[test]
fn independent_baozi_registration_can_record_live_bake_dependencies() {
    use nara_cook::project::{AuthoringSession, read_manifest_config};
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture::write_project(root).unwrap();
    let mut registry = ImporterRegistry::new();
    nara_import_baozi::register(&mut registry).unwrap();
    let index =
        AuthoringSession::with_importers(root, read_manifest_config(root).unwrap(), registry)
            .unwrap()
            .inspect()
            .unwrap();
    let asset = index.resolve(fixture::GLTF_ID).unwrap();
    let (bundle, _) = nara_cook::delivery::import_bake_model(&index, asset).unwrap();
    assert_eq!(bundle.primary().kind, NpakEntryKind::Model);
}

#[test]
fn check_reports_missing_baozi_sidecars_and_fixes_them_on_request() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture::write_project(root).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'baozi-fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();

    let assets = root.join(fixture::ASSET_ROOT);
    for (path, _) in fixture::MODELS {
        fs::remove_file(assets.join(format!("{path}.meta"))).unwrap();
    }
    let diagnostics = check_project(root).unwrap();
    assert_eq!(
        diagnostics
            .iter()
            .filter(|entry| entry.code == "nara.assets.missing_sidecar")
            .count(),
        fixture::MODELS.len()
    );
    for (path, _) in fixture::MODELS {
        assert!(!assets.join(format!("{path}.meta")).exists());
    }
    check_project_with_options(root, CheckOptions { fix_sidecars: true }).unwrap();
    for (path, _) in fixture::MODELS {
        let sidecar = fs::read_to_string(assets.join(format!("{path}.meta"))).unwrap();
        assert_eq!(
            AssetMeta::from_ron(sidecar).unwrap().importer(),
            nara_import_baozi::IMPORTER_ID,
            "{path}"
        );
    }
}

#[test]
fn cooks_3d_prefab_products_and_reloads_saved_scene_data_atomically() {
    const SCENE: &str = "a3f0ba10-0100-7000-8000-000000000101";
    const PREFAB: &str = "a3f0ba10-0100-7000-8000-000000000102";
    const ROOT: &str = "a3f0ba10-0100-7000-8000-000000000103";
    const CHILD: &str = "a3f0ba10-0100-7000-8000-000000000104";
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture::write_project(root).unwrap();
    fs::write(root.join("nara.toml"), format!("[project]\nname = 'Scene fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE}']\n")).unwrap();
    let assets = root.join(fixture::ASSET_ROOT);
    let scene_path = assets.join("panel.scene.ron");
    let prefab_path = assets.join("panel.prefab.ron");
    for (name, id, importer) in [
        ("panel.scene.ron", SCENE, "nara.scene"),
        ("panel.prefab.ron", PREFAB, "nara.prefab"),
    ] {
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    fs::write(
        &scene_path,
        format!(
            r#"Scene(version: 1, id: "{SCENE}", entities: [(
        id: "{ROOT}", name: "Mounted Panel", prefab: "{PREFAB}",
        overrides: {{"nara.Transform.translation": (2.0, 3.0, 4.0)}},
    )])"#
        ),
    )
    .unwrap();
    let glb = fixture::GLB_ID;
    let prefab = format!(
        r#"Prefab(version: 1, id: "{PREFAB}", entities: [(
        id: "{CHILD}", name: "Panel", components: {{
            "nara.Transform": (), "nara.ModelScene3dSource": (model: "{glb}"),
            "nara.PointLight": (intensity: 6.0),
        }},
    )])"#
    );
    fs::write(&prefab_path, &prefab).unwrap();

    let report = cook(root);
    let archive = NpakArchive::from_bytes(fs::read(report.archive).unwrap()).unwrap();
    let scene = primary(SCENE);
    let panel = primary(glb);
    let scene_bytes = archive
        .read_product_kind(scene, NpakEntryKind::Scene)
        .unwrap();
    assert_eq!(
        CookedScene::parse(&scene_bytes)
            .unwrap()
            .asset_dependencies(),
        [panel]
    );
    let model = ModelAsset::from_cooked(
        &archive
            .read_product_kind(panel, NpakEntryKind::Model)
            .unwrap(),
    )
    .unwrap();
    let mesh = model
        .nodes()
        .iter()
        .find_map(|row| row.primitives.first())
        .unwrap()
        .mesh;
    assert!(archive.read_product_kind(mesh, NpakEntryKind::Mesh).is_ok());

    let mut importers = ImporterRegistry::new();
    nara_import_baozi::register(&mut importers).unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        root,
        fixture::ASSET_ROOT,
        importers,
        "development",
    )
    .unwrap();
    let watcher = AssetWatcher::under(root, &assets).unwrap();
    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    register_model_asset_loaders(&mut app).unwrap();
    app.register_asset_loader(ImageAssetLoader).unwrap();
    app.register_asset_loader(PropertyAnimationLoader).unwrap();
    register_skeletal_asset_loaders(&mut app).unwrap();
    app.set_asset_source(source.clone()).unwrap();
    let instance = switch_scene_sync(app.world_mut().unwrap(), scene.source_id()).unwrap();
    let authored = ROOT.parse().unwrap();
    let entity = app
        .world()
        .resource::<SceneManager>()
        .entities(instance)
        .unwrap()[&authored];
    assert_eq!(
        app.world().get::<Transform>(entity).unwrap().translation,
        Vec3::new(2.0, 3.0, 4.0)
    );
    assert_eq!(
        app.world().get::<ModelScene3dSource>(entity).unwrap().model,
        panel
    );

    let bad = prefab.replace(
        "\"nara.PointLight\"",
        &format!(r#""nara.Mesh3d": "{glb}", "nara.PointLight""#),
    );
    fs::write(&prefab_path, &bad).unwrap();
    update_until(&mut app, "3D prefab edit notification", |_| {
        watcher.take_changed().unwrap()
    });
    let mut kinds = SceneDependencyKinds::default();
    kinds
        .register(Mesh3d::visit_asset_links)
        .register(ModelScene3dSource::visit_asset_links);
    let loader = SceneAssetLoader::default().with_dependency_kinds(kinds);
    let conflict = prepare_asset_product(&source, scene, &loader)
        .err()
        .expect("conflicting expected kinds must fail scene decode")
        .to_string();
    assert!(
        conflict.contains("conflicting expected kinds Mesh and Model"),
        "unexpected conflict error: {conflict}"
    );
    assert_eq!(
        app.world().resource::<SceneManager>().main_instance(),
        Some(instance)
    );
    assert_eq!(
        app.world().get::<PointLight>(entity).unwrap().intensity,
        6.0
    );
    assert!(
        matches!(cook_project(root, ProjectTrust::Untrusted, || false, |_| {}),
        Err(DeliveryError::WrongProductKind { reference, expected: NpakEntryKind::Mesh, actual: NpakEntryKind::Model, .. }) if reference == panel)
    );

    let wrong_kind = prefab.replace(
        &format!(r#""nara.ModelScene3dSource": (model: "{glb}"),"#),
        &format!(r#""nara.Mesh3d": "{glb}","#),
    );
    fs::write(&prefab_path, &wrong_kind).unwrap();
    update_until(&mut app, "3D prefab wrong-kind edit notification", |_| {
        watcher.take_changed().unwrap()
    });
    let mismatch = prepare_asset_product(&source, scene, &loader)
        .err()
        .expect("wrong product kind must fail scene decode")
        .to_string();
    assert!(
        mismatch.contains("has kind Model; expected Mesh"),
        "unexpected kind mismatch error: {mismatch}"
    );
    assert_eq!(
        app.world().resource::<SceneManager>().main_instance(),
        Some(instance)
    );
    assert_eq!(
        app.world().get::<PointLight>(entity).unwrap().intensity,
        6.0
    );

    let mesh_text = format!("product:{glb}/{}", mesh.product().as_subproduct().unwrap());
    fs::write(
        &prefab_path,
        bad.replace(
            &format!(r#""nara.Mesh3d": "{glb}""#),
            &format!(r#""nara.Mesh3d": "{mesh_text}""#),
        )
        .replace("6.0", "8.0"),
    )
    .unwrap();
    update_until(&mut app, "3D prefab recovery notification", |_| {
        watcher.take_changed().unwrap()
    });
    let candidate = load(&source, scene, loader);
    let next = switch_scene_asset_sync(
        app.world_mut().unwrap(),
        scene.source_id(),
        candidate.value(),
    )
    .unwrap();
    let world = app.world();
    assert!(world.get_entity(entity).is_err());
    let entity = world.resource::<SceneManager>().entities(next).unwrap()[&authored];
    assert_eq!(world.get::<PointLight>(entity).unwrap().intensity, 8.0);
    assert_eq!(
        world
            .get::<Mesh3d>(entity)
            .unwrap()
            .0
            .product_ref()
            .unwrap(),
        mesh
    );
    assert!(
        NpakArchive::from_bytes(fs::read(cook(root).archive).unwrap())
            .unwrap()
            .entry_product(mesh)
            .is_some()
    );
}

#[test]
fn cook_packs_all_models_and_invalidates_each_companion_independently() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture::write_project(root).unwrap();

    let cold = cook(root);
    assert_eq!(
        (cold.cache_hits, cold.cache_misses),
        (0, fixture::MODELS.len())
    );
    let bytes = fs::read(&cold.archive).unwrap();
    let warm = cook(root);
    assert_eq!(
        (warm.cache_hits, warm.cache_misses),
        (fixture::MODELS.len(), 0)
    );
    assert_eq!(fs::read(&warm.archive).unwrap(), bytes);

    let archive = Arc::new(NpakArchive::from_bytes(bytes).unwrap());
    assert_eq!(archive.entries().len(), cold.assets);
    let source_ids = fixture::MODELS.map(|(_, id)| primary(id).source_id());
    assert!(
        archive
            .entries()
            .iter()
            .all(|entry| source_ids.contains(&entry.id))
    );
    let source = RuntimeAssetSource::from_npak_archive(Arc::clone(&archive));
    let (gltf, obj) = check_models(&source);

    fixture::edit_gltf_bin(root, EDITED_LIFT_Y).unwrap();
    let bin_edit = recook_changed(root, &archive, &[gltf.lift, gltf.skeletal_lift]);
    let bytes = bin_edit
        .read_product_kind(gltf.lift, NpakEntryKind::PropertyAnimation)
        .unwrap();
    let clip = PropertyAnimationClip::from_cooked(&bytes).unwrap();
    assert_lift(&clip, EDITED_LIFT_Y);
    let skeletal_bytes = bin_edit
        .read_product_kind(gltf.skeletal_lift, NpakEntryKind::SkeletalClip)
        .unwrap();
    SkeletalClipAsset::validate_bytes(&skeletal_bytes).unwrap();

    fixture::edit_obj_mtl(root, EDITED_DIFFUSE).unwrap();
    let mtl_edit = recook_one(root, &bin_edit, obj.material);
    let bytes = mtl_edit
        .read_product_kind(obj.material, NpakEntryKind::Material3d)
        .unwrap();
    let material = Material3dAsset::from_cooked(&bytes).unwrap();
    assert_diffuse(&material, EDITED_DIFFUSE, obj.albedo);

    fixture::edit_obj_png(root).unwrap();
    let obj_png_edit = recook_one(root, &mtl_edit, obj.albedo);
    let bytes = obj_png_edit
        .read_product_kind(obj.albedo, NpakEntryKind::Image)
        .unwrap();
    let image = ImageAsset::from_cooked(&bytes).unwrap();
    assert_pixel(&image, ImageColorSpace::Srgb, EDITED_ALBEDO);

    fixture::edit_gltf_png(root).unwrap();
    let gltf_png_edit = recook_one(root, &obj_png_edit, gltf.albedo);
    let bytes = gltf_png_edit
        .read_product_kind(gltf.albedo, NpakEntryKind::Image)
        .unwrap();
    let image = ImageAsset::from_cooked(&bytes).unwrap();
    assert_pixel(&image, ImageColorSpace::Srgb, EDITED_ALBEDO);
}

#[test]
fn development_watch_refreshes_resident_products_and_preserves_handles() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fixture::write_project(root).unwrap();
    assert_eq!(cook(root).cache_misses, fixture::MODELS.len());
    let mut importers = ImporterRegistry::new();
    nara_import_baozi::register(&mut importers).unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers_and_cache(
        root,
        fixture::ASSET_ROOT,
        importers,
    )
    .unwrap();
    let (gltf, obj) = check_models(&source);

    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    register_model_asset_loaders(&mut app).unwrap();
    app.register_asset_loader(ImageAssetLoader).unwrap();
    app.register_asset_loader(PropertyAnimationLoader).unwrap();
    app.set_asset_source(source).unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    let world = app.world_mut().unwrap();

    let lift = load_asset_product_sync::<PropertyAnimationClip>(world, gltf.lift).unwrap();
    let paint = load_asset_product_sync::<Material3dAsset>(world, obj.material).unwrap();
    let obj_image = load_asset_product_sync::<ImageAsset>(world, obj.albedo).unwrap();
    let gltf_image = load_asset_product_sync::<ImageAsset>(world, gltf.albedo).unwrap();
    let gltf_revision = world
        .resource::<Assets<ImageAsset>>()
        .slot_revision(gltf_image);
    let obj_revision = world
        .resource::<Assets<ImageAsset>>()
        .slot_revision(obj_image);

    fixture::edit_gltf_bin(root, EDITED_LIFT_Y).unwrap();
    update_until(&mut app, "glTF buffer reload", |app| {
        let clips = app.world().resource::<Assets<PropertyAnimationClip>>();
        let clip = clips.get(lift).unwrap();
        track(clip, "translation").sample(clip.duration()).as_ref()
            == &KeyframeValue::Vec3(Vec3::Y * EDITED_LIFT_Y)
    });
    let clip = app
        .world()
        .resource::<Assets<PropertyAnimationClip>>()
        .get(lift)
        .unwrap();
    assert_lift(clip, EDITED_LIFT_Y);
    assert_eq!(
        app.world()
            .resource::<Assets<ImageAsset>>()
            .slot_revision(gltf_image),
        gltf_revision
    );

    fixture::edit_obj_mtl(root, EDITED_DIFFUSE).unwrap();
    update_until(&mut app, "OBJ material reload", |app| {
        let materials = app.world().resource::<Assets<Material3dAsset>>();
        let [r, g, b] = EDITED_DIFFUSE;
        materials.get(paint).unwrap().descriptor().base_color == Color::rgb(r, g, b)
    });
    let material = app
        .world()
        .resource::<Assets<Material3dAsset>>()
        .get(paint)
        .unwrap();
    assert_diffuse(material, EDITED_DIFFUSE, obj.albedo);
    assert_eq!(
        app.world()
            .resource::<Assets<ImageAsset>>()
            .slot_revision(obj_image),
        obj_revision
    );

    fs::write(
        root.join(fixture::ASSET_ROOT).join(fixture::OBJ_ALBEDO),
        b"invalid PNG",
    )
    .unwrap();
    update_until(&mut app, "OBJ texture reload failure", |app| {
        let states = app.world().resource::<AssetStates>();
        matches!(
            states.state(obj_image.id()).unwrap().load_state(),
            LoadState::Failed { .. }
        )
    });
    assert_pixel(
        app.world()
            .resource::<Assets<ImageAsset>>()
            .get(obj_image)
            .unwrap(),
        ImageColorSpace::Srgb,
        ALBEDO,
    );

    fixture::edit_obj_png(root).unwrap();
    update_until(&mut app, "OBJ texture recovery", |app| {
        let images = app.world().resource::<Assets<ImageAsset>>();
        images.get(obj_image).unwrap().pixels() == EDITED_ALBEDO
    });
    let images = app.world().resource::<Assets<ImageAsset>>();
    assert_pixel(
        images.get(obj_image).unwrap(),
        ImageColorSpace::Srgb,
        EDITED_ALBEDO,
    );
    assert_pixel(
        images.get(gltf_image).unwrap(),
        ImageColorSpace::Srgb,
        ALBEDO,
    );

    fixture::edit_gltf_png(root).unwrap();
    update_until(&mut app, "glTF texture reload", |app| {
        let images = app.world().resource::<Assets<ImageAsset>>();
        images.get(gltf_image).unwrap().pixels() == EDITED_ALBEDO
    });
    let images = app.world().resource::<Assets<ImageAsset>>();
    assert_pixel(
        images.get(gltf_image).unwrap(),
        ImageColorSpace::Srgb,
        EDITED_ALBEDO,
    );
}

fn update_until(app: &mut App, description: &str, ready: impl FnMut(&App) -> bool) {
    super::update_until(app, None, Duration::from_secs(5), description, ready);
}

struct GltfProducts {
    lift: AssetProductRef,
    skeletal_lift: AssetProductRef,
    albedo: AssetProductRef,
}

struct ObjProducts {
    material: AssetProductRef,
    albedo: AssetProductRef,
}

fn check_models(source: &RuntimeAssetSource) -> (GltfProducts, ObjProducts) {
    check_rigged_model(source, fixture::GLB_ID);
    let gltf = check_rigged_model(source, fixture::GLTF_ID);
    let (obj, primitive, _) = load_panel(source, fixture::OBJ_ID);
    assert!(obj.value().nodes().iter().all(|node| node.skin.is_none()));
    let material = primitive.material.unwrap();
    let paint = load(source, material, Material3dAssetLoader);
    let albedo = paint
        .value()
        .descriptor()
        .base_color_texture
        .as_ref()
        .unwrap()
        .texture
        .product_ref()
        .unwrap();
    assert_diffuse(paint.value(), fixture::OBJ_DIFFUSE, albedo);
    assert_pixel(
        load(source, albedo, ImageAssetLoader).value(),
        ImageColorSpace::Srgb,
        ALBEDO,
    );

    for (_, id) in fixture::MODELS.into_iter().skip(3) {
        let (model, _, mesh) = load_panel(source, id);
        assert!(model.value().nodes().iter().all(|node| node.skin.is_none()));
        assert!(model.value().animation_clips().is_empty());
        assert!(mesh.value().attributes().skin.is_none());
    }
    (gltf, ObjProducts { material, albedo })
}

fn check_rigged_model(source: &RuntimeAssetSource, id: &str) -> GltfProducts {
    let (model, primitive, mesh) = load_panel(source, id);
    let model = model.value();
    let nodes = model.nodes();
    let panel = nodes.iter().find(|node| node.name == "Panel").unwrap();
    let skin = panel.skin.as_ref().unwrap();
    let [root_index, tip_index] = skin.joints.as_slice() else {
        panic!("{id} must bind two palette slots");
    };
    let root = &nodes[*root_index as usize];
    let tip = &nodes[*tip_index as usize];
    assert_eq!((&*root.name, &*tip.name), ("Root", "Tip"));
    assert_eq!(tip.parent, Some(*root_index));
    assert_eq!(tip.local_transform.translation.y, fixture::REST_Y);

    let skeleton = load(source, skin.skeleton, SkeletonAssetLoader);
    let [root_joint, tip_joint] = skeleton.value().joints() else {
        panic!("{id} must cook two joints");
    };
    assert_eq!((&root_joint.name, &tip_joint.name), (&root.name, &tip.name));
    assert_eq!((root_joint.parent, tip_joint.parent), (None, Some(0)));
    assert_eq!(tip_joint.inverse_bind.translation.y, -fixture::REST_Y);
    let mesh = mesh.value();
    mesh.validate_skin(skeleton.value()).unwrap();
    let attributes = mesh.attributes();
    assert!(
        attributes
            .tangents
            .as_ref()
            .unwrap()
            .iter()
            .all(|tangent| tangent.w.abs() == 1.0)
    );
    for (position, vertex) in mesh
        .positions()
        .iter()
        .zip(attributes.skin.as_ref().unwrap())
    {
        let mut weights = [0.0; 2];
        for (joint, weight) in vertex.joints.into_iter().zip(vertex.weights) {
            weights[usize::from(joint)] += weight;
        }
        assert_eq!(
            weights,
            if position.y < 0.0 {
                [1.0, 0.0]
            } else {
                [0.25, 0.75]
            }
        );
    }

    let [lift, turn] = model.animation_clips() else {
        panic!("{id} must cook both TRS clips");
    };
    let [skeletal_lift, skeletal_turn] = model.typed_clips() else {
        panic!("{id} must cook both PCLIP skeletal clips");
    };
    for clip in [skeletal_lift, skeletal_turn] {
        assert_eq!(clip.kind, ModelClipKind::SkeletalClip);
        let cooked = load(source, clip.product, SkeletalClipLoader);
        assert!(cooked.value().joint_count() >= 2);
    }
    for reference in [lift, turn] {
        let clip = load(source, *reference, PropertyAnimationLoader);
        let clip = clip.value();
        assert_eq!(clip.duration(), Duration::from_secs(1));
        assert_eq!(clip.tracks().len(), 3);
        for track in clip.tracks() {
            assert_eq!(track.target_child, Some(tip.id));
            assert_eq!(track.component.as_str(), "nara.Transform");
        }
        if reference == lift {
            assert_lift(clip, fixture::LIFT_Y);
        } else {
            assert_lift(clip, fixture::REST_Y);
            let rotation = track(clip, "rotation").sample(MIDPOINT);
            let KeyframeValue::Quat(rotation) = rotation.as_ref() else {
                panic!("{id} must cook a rotation quaternion");
            };
            let expected = Quat::from_rotation_y(std::f32::consts::FRAC_PI_4);
            assert!(rotation.dot(expected).abs() > 0.9999, "{id}: {rotation:?}");
            assert_eq!(
                track(clip, "scale").sample(MIDPOINT).as_ref(),
                &KeyframeValue::Vec3(Vec3::new(1.25, 1.125, 1.25)),
            );
        }
    }

    let material = load(source, primitive.material.unwrap(), Material3dAssetLoader);
    let paint = material.value().descriptor();
    assert_eq!((paint.metallic, paint.roughness), (0.5, 0.75));
    let albedo = paint
        .base_color_texture
        .as_ref()
        .unwrap()
        .texture
        .product_ref()
        .unwrap();
    for (reference, color, pixels) in [
        (albedo, ImageColorSpace::Srgb, ALBEDO),
        (
            paint
                .normal_texture
                .as_ref()
                .unwrap()
                .texture
                .product_ref()
                .unwrap(),
            ImageColorSpace::Linear,
            [128, 190, 238, 255],
        ),
        (
            paint
                .metallic_roughness_texture
                .as_ref()
                .unwrap()
                .texture
                .product_ref()
                .unwrap(),
            ImageColorSpace::Linear,
            [255, 154, 35, 255],
        ),
    ] {
        assert_pixel(
            load(source, reference, ImageAssetLoader).value(),
            color,
            pixels,
        );
    }
    GltfProducts {
        lift: *lift,
        skeletal_lift: skeletal_lift.product,
        albedo,
    }
}

fn load_panel(
    source: &RuntimeAssetSource,
    id: &str,
) -> (
    PreparedAsset<ModelAsset>,
    ModelPrimitive,
    PreparedAsset<MeshAsset>,
) {
    let model = load(source, primary(id), ModelAssetLoader);
    let mut primitives = model
        .value()
        .nodes()
        .iter()
        .flat_map(|node| &node.primitives);
    let primitive = *primitives.next().expect("the panel must have a mesh");
    assert!(
        primitives.next().is_none(),
        "{id} should have one drawable primitive"
    );
    let mesh = load(source, primitive.mesh, MeshAssetLoader);
    let value = mesh.value();
    assert_eq!(value.topology(), MeshTopology::TriangleList, "{id}");
    assert_eq!(value.indices().len(), 6, "{id}");
    assert!(value.positions().len() >= 4, "{id}");
    assert!(
        value
            .attributes()
            .normals
            .as_ref()
            .unwrap()
            .iter()
            .all(|normal| normal.is_normalized())
    );
    (model, primitive, mesh)
}

fn assert_lift(clip: &PropertyAnimationClip, end_y: f32) {
    let translation = track(clip, "translation");
    assert_eq!(
        translation.sample(MIDPOINT).as_ref(),
        &KeyframeValue::Vec3(Vec3::Y * (fixture::REST_Y + end_y) * 0.5),
    );
    assert_eq!(
        translation.sample(clip.duration()).as_ref(),
        &KeyframeValue::Vec3(Vec3::Y * end_y),
    );
}

fn track<'a>(clip: &'a PropertyAnimationClip, field: &str) -> &'a PropertyTrack {
    clip.tracks()
        .iter()
        .find(|track| track.path.top_level_field() == Some(field))
        .unwrap_or_else(|| panic!("missing {field} track"))
}

fn assert_diffuse(material: &Material3dAsset, [r, g, b]: [f32; 3], albedo: AssetProductRef) {
    let paint = material.descriptor();
    assert_eq!(paint.base_color, Color::rgb(r, g, b));
    assert_eq!(
        paint
            .base_color_texture
            .as_ref()
            .unwrap()
            .texture
            .product_ref()
            .unwrap(),
        albedo
    );
}

fn assert_pixel(image: &ImageAsset, color: ImageColorSpace, pixels: [u8; 4]) {
    assert_eq!(image.extent(), ImageExtent::new(1, 1));
    assert_eq!(image.color_space(), color);
    assert_eq!(image.pixels(), pixels);
}

fn primary(id: &str) -> AssetProductRef {
    AssetProductRef::primary(id.parse().unwrap())
}

fn load<L: AssetLoader>(
    source: &RuntimeAssetSource,
    product: AssetProductRef,
    loader: L,
) -> PreparedAsset<L::Asset> {
    prepare_asset_product(source, product, &loader)
        .unwrap_or_else(|error| panic!("loading {product}: {error}"))
}

fn cook(project: &Path) -> DeliveryReport {
    cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap()
}

fn recook_one(project: &Path, before: &NpakArchive, changed: AssetProductRef) -> NpakArchive {
    recook_changed(project, before, &[changed])
}

fn recook_changed(
    project: &Path,
    before: &NpakArchive,
    expected: &[AssetProductRef],
) -> NpakArchive {
    let report = cook(project);
    assert_eq!(
        (report.cache_hits, report.cache_misses),
        (fixture::MODELS.len() - 1, 1)
    );
    let after = NpakArchive::from_bytes(fs::read(report.archive).unwrap()).unwrap();
    assert_eq!(after.entries().len(), before.entries().len());
    let mut changes = Vec::new();
    for (old, new) in before.entries().iter().zip(after.entries()) {
        let reference = old.reference();
        assert_eq!((new.reference(), new.kind), (reference, old.kind));
        if before.read_product(reference).unwrap() != after.read_product(reference).unwrap() {
            changes.push(reference);
        }
    }
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(changes, expected);
    after
}

#[test]
fn baozi_upgrade_invalidates_stale_v1_import_cache_entries() {
    use nara_asset::{
        AssetImporter, AssetSourcePath, ImportContext, ImportError, ImportedBundle,
        ImportedProduct, cook::ImportCache,
    };

    struct LegacyV1Importer;

    impl AssetImporter for LegacyV1Importer {
        fn id(&self) -> &str {
            nara_import_baozi::IMPORTER_ID
        }

        fn version(&self) -> &str {
            "nara.baozi.v1"
        }

        fn extensions(&self) -> &[&str] {
            nara_asset::MODEL_EXTENSIONS
        }

        fn import(
            &self,
            _bytes: &[u8],
            ctx: &ImportContext<'_>,
        ) -> Result<ImportedBundle, ImportError> {
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(ctx.source_id()),
                    NpakEntryKind::Model,
                    vec![1, 2, 3],
                    Vec::new(),
                ),
                Vec::new(),
            )
        }
    }

    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap();
    let meta = AssetMeta::from_ron(
        r#"AssetMeta(id: "a3f0ba10-0999-7000-8000-000000000001", importer: "nara.baozi", settings: ())"#,
    )
    .unwrap();
    let source_path = AssetSourcePath::new("models/rotation_edge.gltf").unwrap();
    let context = ImportContext::new(&meta, "desktop").with_source_path(&source_path);
    // Node rotation outside [-1, 1] in raw JSON was accepted by baozi 0.1.1 after f32 rounding,
    // and is rejected by baozi 0.2.2.
    let gltf = br#"{
        "asset": {"version": "2.0"},
        "buffers": [{"byteLength": 36, "uri": "data:application/octet-stream;base64,AAAAAAAAAAAAAAAAAACAPwAAAAAAAAAAAAAAAAAAgD8AAAAA"}],
        "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": 36}],
        "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        "nodes": [{"mesh": 0, "rotation": [0, 0, 0, -1.00000001]}]
    }"#;

    let mut legacy_registry = ImporterRegistry::new();
    legacy_registry.register(LegacyV1Importer).unwrap();
    let (_, legacy_hit) = cache
        .get_or_import_bundle(&legacy_registry, gltf, &context)
        .unwrap();
    assert!(!legacy_hit);

    let mut current_registry = ImporterRegistry::new();
    nara_import_baozi::register(&mut current_registry).unwrap();
    let warm_error = cache
        .get_or_import_bundle(&current_registry, gltf, &context)
        .unwrap_err();
    let cold_project = tempfile::tempdir().unwrap();
    let cold_cache = ImportCache::new(cold_project.path()).unwrap();
    let cold_error = cold_cache
        .get_or_import_bundle(&current_registry, gltf, &context)
        .unwrap_err();
    assert_eq!(warm_error.to_string(), cold_error.to_string());
}
