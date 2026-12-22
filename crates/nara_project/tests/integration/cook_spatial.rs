use std::{fs, path::Path};

use nara_asset::cooked::{NpakArchive, NpakEntryKind};
use nara_cook::{
    delivery::{DeliveryError, cook_project, cook_project_with_importers, default_importers},
    process::ProjectTrust,
    source::{Inspection, inspection_catalog},
    spatial_migration::stage_spatial_migration,
};
use nara_core::{EntityUuid, Quat, Vec2, Vec3};
use nara_reflect::{ComponentSchemaCatalog, ComponentTypeId, Schema};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, prefab::expand_prefabs},
    cook::{cook_flattened_scene, cook_prefab},
    cooked::{CookedPrefab, CookedScene, CookedSceneError},
    spatial::{OriginExempt, RenderOrder2d, Transform},
};

const ENTRY: &str = "0193a100-1111-7000-8000-000000000001";
const PREFAB: &str = "0193a100-1111-7000-8000-000000000002";
const INNER: &str = "0193a100-1111-7000-8000-000000000003";
const CLIP: &str = "0193a100-1111-7000-8000-000000000004";
const TIMELINE: &str = "0193a100-1111-7000-8000-000000000005";
const OWNER: &str = "0513a100-1111-7000-8000-000000000005";
const CHILD: &str = "0513a100-1111-7000-8000-000000000006";
const ABSENT: &str = "0513a100-1111-7000-8000-000000000007";

#[derive(Schema)]
#[schema(crate = "nara_reflect", id = "nara.Transform2d", version = 1)]
struct RetiredPlanar {
    translation: Vec2,
    rotation: f32,
    scale: Vec2,
    z: f32,
}

#[derive(Schema)]
#[schema(crate = "nara_reflect", id = "nara.Transform3d", version = 1)]
struct RetiredVolume {
    translation: Vec3,
    rotation: Quat,
    scale: Vec3,
}

#[test]
fn delivery_rejects_retired_scene_and_prefab_columns_before_publishing() {
    use nara_asset::ImportedBundle;

    let folder = tempfile::tempdir().unwrap();
    let project = folder.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(project.join("nara.toml"), format!(
        "[project]\nname = 'Spatial fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{ENTRY}']\n",
    )).unwrap();
    let path = assets.join("spatial.fixture");
    fs::write(
        assets.join("spatial.fixture.meta"),
        format!(r#"AssetMeta(id: "{ENTRY}", importer: "fixture.spatial", settings: ())"#,),
    )
    .unwrap();
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.spatial", "1", |bytes, ctx| {
            let kind = if bytes.starts_with(b"NPRF") {
                NpakEntryKind::Prefab
            } else {
                NpakEntryKind::Scene
            };
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                kind,
                bytes.to_vec(),
                Vec::new(),
            ))
        })
        .unwrap();
    let cook = || {
        cook_project_with_importers(
            project,
            ProjectTrust::Untrusted,
            importers.clone(),
            || false,
            |_| {},
        )
    };
    let entity: EntityUuid = ENTRY.parse().unwrap();
    let mut doc = SceneDocument::new(ENTRY.parse().unwrap());
    let mut row = SceneEntity::new(entity, "Spatial");
    row.set(&Transform::IDENTITY).unwrap();
    doc.entities.push(row);
    let clean = cook_flattened_scene(&doc, &ComponentSchemaCatalog::default()).unwrap();
    fs::write(&path, clean.bytes).unwrap();
    let archive = cook().unwrap().archive;
    let published = fs::read(&archive).unwrap();

    let schemas = ComponentSchemaCatalog::from_components([
        RetiredPlanar::type_schema().unwrap(),
        RetiredVolume::type_schema().unwrap(),
    ])
    .unwrap();
    let mut planar = SceneEntity::new(entity, "Retired planar");
    planar
        .set(&RetiredPlanar {
            translation: Vec2::ONE,
            rotation: 0.3,
            scale: Vec2::ONE,
            z: 1.25,
        })
        .unwrap();
    let mut volume = SceneEntity::new(entity, "Retired volume");
    volume
        .set(&RetiredVolume {
            translation: Vec3::ONE,
            rotation: Quat::IDENTITY,
            scale: Vec3::ONE,
        })
        .unwrap();
    for (row, component) in [
        (planar, RetiredPlanar::COMPONENT_ID),
        (volume, RetiredVolume::COMPONENT_ID),
    ] {
        doc.entities = vec![row];
        let scene = cook_flattened_scene(&doc, &schemas).unwrap();
        let prefab = cook_prefab(ENTRY.parse().unwrap(), &doc, &schemas, |_| {
            Err("unexpected prefab")
        })
        .unwrap();
        assert!(
            matches!(CookedScene::parse(&scene.bytes), Err(CookedSceneError::RetiredComponent { component: found }) if found == component)
        );
        assert!(
            matches!(CookedPrefab::parse(&prefab.bytes), Err(CookedSceneError::RetiredComponent { component: found }) if found == component)
        );
        for payload in [scene.bytes, prefab.bytes] {
            fs::write(&path, payload).unwrap();
            let error = cook().unwrap_err();
            assert!(
                matches!(error.root_error(), DeliveryError::Asset { id, message, .. }
                if *id == ENTRY.parse().unwrap() && message.contains(component) && message.contains("retired")),
                "{error}"
            );
            assert_eq!(fs::read(&archive).unwrap(), published);
        }
    }
}

#[test]
fn spatial_source_migration_stages_prefab_overrides_and_clips_as_a_batch() {
    let folder = tempfile::tempdir().unwrap();
    let project = folder.path();
    let assets = project.join("assets");
    let output = project.join("converted");
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("nara.toml"),
        format!("[project]\nname = 'Spatial fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{ENTRY}']\nassets = ['{CLIP}']\n"),
    )
    .unwrap();
    let mount: EntityUuid = "0513a100-1111-7000-8000-000000000001".parse().unwrap();
    let sprite: EntityUuid = "0513a100-1111-7000-8000-000000000002".parse().unwrap();
    let delegated: EntityUuid = "0513a100-1111-7000-8000-000000000003".parse().unwrap();
    let retired = RetiredPlanar::COMPONENT_ID;
    let pose = format!(
        r#"Prefab(version: 1, id: "{INNER}", entities: [(id: "{sprite}",
        name: "Sprite", components: {{"{retired}": (translation: (4.0, 5.0)), "nara.OriginExempt": ()}})])"#
    );
    let outer = format!(
        r#"Prefab(version: 1, id: "{PREFAB}", entities: [(id: "{delegated}",
        name: "Delegated", prefab: "{INNER}")])"#
    );
    let scene = format!(
        r#"Scene(version: 1, id: "{ENTRY}", entities: [(id: "{mount}",
        name: "Mount", prefab: "{PREFAB}", overrides: {{"{retired}.z": 2.5}})])"#
    );
    let clip = format!(
        r#"(duration_ns: 10, tracks: [
            (component: "{retired}", path: "z", keyframes: [(time_ns: 0, value: F32(1.5))]),
            (component: "{retired}", path: "scale", keyframes: [(time_ns: 0, value: Vec2((1.2, 1.3)))])
        ])"#
    );
    for (name, id, importer, text) in [
        ("main.scene.ron", ENTRY, "nara.scene", &scene),
        ("outer.prefab.ron", PREFAB, "nara.prefab", &outer),
        ("sprite.prefab.ron", INNER, "nara.prefab", &pose),
        ("depth.anim.ron", CLIP, "nara.property-animation", &clip),
    ] {
        fs::write(assets.join(name), text).unwrap();
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#,),
        )
        .unwrap();
    }
    assert!(stage_spatial_migration(project, &output, &Default::default()).is_err());
    assert!(!output.exists());
    let targets = [sprite].into();
    let files = stage_spatial_migration(project, &output, &targets).unwrap();
    assert_eq!(
        files,
        [
            "assets/depth.anim.ron",
            "assets/main.scene.ron",
            "assets/sprite.prefab.ron"
        ]
    );
    assert_eq!(
        fs::read_to_string(assets.join("main.scene.ron")).unwrap(),
        scene
    );
    let schemas = inspection_catalog(project, &mut Vec::new()).unwrap();
    let read = |path: &str| fs::read_to_string(output.join(path)).unwrap();
    let mut prefab = SceneDocument::parse_with(&read(&files[2]), schemas.components()).unwrap();
    let scene = SceneDocument::parse_with(&read(&files[1]), schemas.components()).unwrap();
    let outer = SceneDocument::parse_with(&outer, schemas.components()).unwrap();
    let expanded = expand_prefabs(&scene, &schemas, |id| {
        if id == INNER.parse().unwrap() {
            Ok::<_, &str>(prefab.clone())
        } else {
            Ok(outer.clone())
        }
    })
    .unwrap();
    let row = &expanded.document.entities[0];
    assert_eq!(
        row.typed::<Transform>().unwrap().unwrap().translation,
        Vec3::new(4.0, 5.0, 0.0)
    );
    assert_eq!(
        row.typed::<RenderOrder2d>().unwrap().unwrap().sub_order,
        2.5
    );
    let clip = read(&files[0]);
    assert!(clip.contains(RenderOrder2d::COMPONENT_ID));
    assert!(clip.contains(r#"path: "sub_order""#));
    assert!(clip.contains(r#"path: "scale.x""#));
    assert!(clip.contains(r#"path: "scale.y""#));

    for file in files {
        fs::copy(output.join(&file), project.join(file)).unwrap();
    }
    let unchanged = stage_spatial_migration(project, &output, &targets).unwrap();
    assert!(unchanged.is_empty());

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let first = cook();
    assert_eq!((first.cache_hits, first.cache_misses), (0, 2));
    let cold = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(cold.clone()).unwrap();
    let bytes = archive
        .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::Scene)
        .unwrap();
    assert!(
        archive
            .read_kind(CLIP.parse().unwrap(), NpakEntryKind::PropertyAnimation)
            .is_ok()
    );
    let mut registry = nara_scene::cooked::CookedRegistry::new();
    registry.register_builtins().unwrap();
    let mut world = nara_ecs::World::new();
    CookedScene::parse(&bytes)
        .unwrap()
        .instantiate(&mut world, &registry)
        .unwrap();
    let (transform, order, _) = world
        .query::<(&Transform, &RenderOrder2d, &OriginExempt)>()
        .single(&world)
        .unwrap();
    assert_eq!(transform.translation, Vec3::new(4.0, 5.0, 0.0));
    assert_eq!(order.sub_order, 2.5);
    let warm = cook();
    assert_eq!((warm.cache_hits, warm.cache_misses), (2, 0));
    assert_eq!(fs::read(&warm.archive).unwrap(), cold);

    let path = assets.join("sprite.prefab.ron");
    prefab.entities[0]
        .components
        .remove(&ComponentTypeId::new(OriginExempt::COMPONENT_ID));
    fs::write(
        &path,
        prefab.to_ron_for_path(&path, schemas.components()).unwrap(),
    )
    .unwrap();
    let recooked = cook();
    assert_eq!((recooked.cache_hits, recooked.cache_misses), (1, 1));
    let revised = NpakArchive::open(recooked.archive)
        .unwrap()
        .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::Scene)
        .unwrap();
    CookedScene::parse(&revised).unwrap();
    // The final 16 bytes of the NSCN v1 header contain the schema-set digest.
    assert_ne!(&revised[16..32], &bytes[16..32]);
}

fn migration_project() -> tempfile::TempDir {
    let folder = tempfile::tempdir().unwrap();
    let project = folder.path();
    fs::create_dir(project.join("assets")).unwrap();
    fs::write(
        project.join("nara.toml"),
        "[project]\nname = 'Spatial fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    source_asset(
        project,
        "main.scene.ron",
        ENTRY,
        "nara.scene",
        &format!(
            r#"Scene(version: 1, id: "{ENTRY}", entities: [(id: "{OWNER}", name: "Owner",
            components: {{"{}": (translation: (1.0, 2.0))}})])"#,
            RetiredPlanar::COMPONENT_ID,
        ),
    );
    folder
}

fn source_asset(project: &Path, name: &str, id: &str, importer: &str, text: &str) {
    fs::write(project.join("assets").join(name), text).unwrap();
    fs::write(
        project.join("assets").join(format!("{name}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )
    .unwrap();
}

#[test]
fn camera_migration_requires_spatial_sources_and_a_fresh_output() {
    use nara_project::workflow::stage_camera_migration;
    let folder = migration_project();
    let project = folder.path();
    let out = project.join("camera");
    let error = stage_camera_migration(project, &out).unwrap_err();
    assert!(error.to_string().contains("migrate-spatial"), "{error}");
    assert!(!out.exists());
    let path = project.join("assets/main.scene.ron");
    let scene = format!(
        r#"Scene(version: 1, id: "{ENTRY}", entities: [(id: "{OWNER}",name: "Camera",components: {{"nara.Camera": ()}})])"#
    );
    fs::write(&path, &scene).unwrap();
    let report = stage_camera_migration(project, &out).unwrap();
    assert!(report.files.is_empty());
    assert_eq!(report.unchanged, 1);
    assert!(!out.exists());
    fs::create_dir(&out).unwrap();
    assert!(stage_camera_migration(project, &out).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), scene);
}

#[test]
fn spatial_migration_rejects_unknown_depth_target_uuids() {
    let folder = migration_project();
    let project = folder.path();
    let output = project.join("converted");
    let error =
        stage_spatial_migration(project, &output, &[ABSENT.parse().unwrap()].into()).unwrap_err();
    assert!(error.to_string().contains("--depth-target"), "{error}");
    assert!(error.to_string().contains(ABSENT), "{error}");

    let clip = format!(
        r#"(duration_ns: 10, tracks: [(target_child: Some("{ABSENT}"),
        component: "{}", path: "z", keyframes: [(time_ns: 0, value: F32(1.5))])])"#,
        RetiredPlanar::COMPONENT_ID,
    );
    source_asset(
        project,
        "depth.anim.ron",
        CLIP,
        "nara.property-animation",
        &clip,
    );
    let other_target = [OWNER.parse().unwrap()].into();
    let error = stage_spatial_migration(project, &output, &other_target).unwrap_err();
    assert_eq!(
        error.diagnostics()[0].path.as_deref(),
        Some("assets/depth.anim.ron")
    );
    assert!(error.to_string().contains(ABSENT), "{error}");
    fs::remove_file(project.join("assets/depth.anim.ron")).unwrap();
    fs::remove_file(project.join("assets/depth.anim.ron.meta")).unwrap();

    source_asset(
        project,
        "depth.timeline.ron",
        TIMELINE,
        "nara.timeline",
        &depth_timeline(ABSENT),
    );
    let error = stage_spatial_migration(project, &output, &other_target).unwrap_err();
    assert_eq!(
        error.diagnostics()[0].path.as_deref(),
        Some("assets/depth.timeline.ron")
    );
    assert!(error.to_string().contains(ABSENT), "{error}");
    assert!(!output.exists());
}

fn depth_timeline(target: &str) -> String {
    format!(
        r#"(version: 1, duration: 1.0, tracks: [Property(target: EntityUuid("{target}"),
        component_type: "{}", field_path: "sub_order",
        keyframes: [(time_secs: 0.0, value: F32(2.0))])])"#,
        RenderOrder2d::COMPONENT_ID,
    )
}

#[test]
fn spatial_migration_materializes_depth_for_authored_animation_bindings() {
    let folder = migration_project();
    let project = folder.path();
    let output = project.join("converted");
    let retired = RetiredPlanar::COMPONENT_ID;
    let timeline_target = "0513a100-1111-7000-8000-000000000008";
    source_asset(
        project,
        "main.scene.ron",
        ENTRY,
        "nara.scene",
        &format!(
            r#"Scene(version: 1, id: "{ENTRY}", entities: [
        (id: "{OWNER}", name: "Owner", prefab: "{INNER}",
            components: {{"nara.AnimationSource": (clip: "{CLIP}")}}),
        (id: "{timeline_target}", name: "Timeline target", components: {{"{retired}": ()}})
    ])"#
        ),
    );
    source_asset(
        project,
        "base.prefab.ron",
        PREFAB,
        "nara.prefab",
        &format!(
            r#"Prefab(version: 1, id: "{PREFAB}", entities: [(id: "{ENTRY}", name: "Root")])"#,
        ),
    );
    source_asset(
        project,
        "variant.prefab.ron",
        INNER,
        "nara.prefab",
        &format!(
            r#"Prefab(version: 1, id: "{INNER}", variant: (base_prefab: "{PREFAB}",
        added_children: [(id: "{CHILD}", name: "Explicit target", parent: Some("{ENTRY}"),
        components: {{"{retired}": ()}})]))"#,
        ),
    );
    let clip = format!(
        r#"(duration_ns: 10, tracks: [
        (component: "{retired}", path: "z", keyframes: [(time_ns: 0, value: F32(1.5))]),
        (target_child: Some("{CHILD}"), component: "{retired}", path: "z",
         keyframes: [(time_ns: 0, value: F32(1.5))])])"#,
    );
    source_asset(
        project,
        "depth.anim.ron",
        CLIP,
        "nara.property-animation",
        &clip,
    );
    source_asset(
        project,
        "depth.timeline.ron",
        TIMELINE,
        "nara.timeline",
        &depth_timeline(timeline_target),
    );

    assert_eq!(
        stage_spatial_migration(project, &output, &Default::default()).unwrap(),
        [
            "assets/depth.anim.ron",
            "assets/main.scene.ron",
            "assets/variant.prefab.ron"
        ],
    );
    let catalog = inspection_catalog(project, &mut Vec::new()).unwrap();
    let staged = |name| {
        SceneDocument::parse_with(
            &fs::read_to_string(output.join("assets").join(name)).unwrap(),
            catalog.components(),
        )
        .unwrap()
    };
    let scene = staged("main.scene.ron");
    let variant = staged("variant.prefab.ron").variant.unwrap();
    for row in scene.entities.iter().chain(&variant.added_children) {
        assert_eq!(
            row.typed::<RenderOrder2d>().unwrap(),
            Some(RenderOrder2d::default())
        );
    }
}

#[test]
fn spatial_migration_rejects_incomplete_inventories() {
    let folder = migration_project();
    let project = folder.path();
    let assets = project.join("assets");
    let output = project.join("converted");
    let attempt = || stage_spatial_migration(project, &output, &Default::default());
    let manifest = project.join("nara.toml");
    let config = fs::read_to_string(&manifest).unwrap();
    fs::write(project.join("file-root"), "file").unwrap();
    fs::write(
        &manifest,
        format!("{config}\n[paths]\nassets = 'file-root'\n"),
    )
    .unwrap();
    assert_eq!(
        attempt().unwrap_err().diagnostics()[0].code,
        "nara.assets.invalid_entry"
    );
    fs::write(&manifest, config).unwrap();

    let invalid = assets.join("invalid.png.meta");
    fs::create_dir(&invalid).unwrap();
    let error = attempt().unwrap_err();
    assert_eq!(error.diagnostics()[0].code, "nara.assets.invalid_entry");
    assert!(error.to_string().contains("invalid.png.meta"), "{error}");
    fs::remove_dir(invalid).unwrap();

    source_asset(
        project,
        "conflict.png",
        ENTRY,
        "nara.image",
        "not used by migration",
    );
    assert_eq!(
        attempt().unwrap_err().diagnostics()[0].code,
        "nara.assets.duplicate_asset_id"
    );
    assert!(!output.exists());

    fs::write(assets.join("conflict.png.meta"), "invalid sidecar").unwrap();
    fs::write(assets.join("missing.png"), "missing sidecar").unwrap();
    assert_eq!(attempt().unwrap(), ["assets/main.scene.ron"]);
}

#[test]
fn spatial_migration_requires_staging_outside_the_active_asset_scan() {
    let folder = migration_project();
    let project = folder.path();
    let output = project.join("assets/staged");
    let attempt = || stage_spatial_migration(project, &output, &Default::default());
    let error = attempt().unwrap_err();
    assert!(
        error.to_string().contains("inside the scanned asset root"),
        "{error}"
    );
    assert!(!output.exists());
    let hidden = project.join("assets/.staged");
    assert!(stage_spatial_migration(project, &hidden, &Default::default()).is_err());
    assert!(!hidden.exists());

    let ignore = project.join(".naraignore");
    fs::write(&ignore, "staged/\n!assets/staged/assets/main.scene.ron\n").unwrap();
    assert!(attempt().is_err());
    assert!(!output.exists());

    fs::write(ignore, "staged/\n").unwrap();
    assert_eq!(attempt().unwrap(), ["assets/main.scene.ron"]);
    assert!(output.join("assets/main.scene.ron").is_file());
    let index = Inspection::open(project).unwrap();
    assert!(
        index.scan_report().errors.is_empty(),
        "{:?}",
        index.scan_report().errors
    );
    assert_eq!(index.scan_report().database.records().count(), 1);
}

#[test]
fn spatial_migration_ignores_configured_external_importers() {
    let folder = migration_project();
    let project = folder.path();
    let manifest = project.join("nara.toml");
    let config = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        format!(
            r#"{config}
[[plugins.external_importers.tools]]
tool_id = "studio.dialogue"
executable = "tools/dialogue"
extensions = ["dialogue"]
version = "v1"
timeout_ms = 1000
max_stdout_bytes = 8192
max_stderr_bytes = 8192
"#
        ),
    )
    .unwrap();
    source_asset(
        project,
        "lines.dialogue",
        CLIP,
        "studio.dialogue",
        "not used by migration",
    );
    let Err(error) = Inspection::open(project) else {
        panic!("ordinary inspection should enforce the external tool trust policy");
    };
    assert!(error.to_string().contains("--trusted"), "{error}");
    let output = project.join("converted");
    let files = stage_spatial_migration(project, &output, &Default::default()).unwrap();
    assert_eq!(files, ["assets/main.scene.ron"]);
}

fn planar_camera_id() -> String {
    format!("nara.Camera{}Source", "2d")
}

fn camera_fixture() -> tempfile::TempDir {
    let folder = migration_project();
    source_asset(
        folder.path(),
        "main.scene.ron",
        ENTRY,
        "nara.scene",
        &format!(
            r#"Scene(version:1,id:"{ENTRY}",entities:[(id:"{OWNER}",name:"Lens",components:{{"{}":(viewport_height:360.,order:3),"nara.AnimationSource":(clip:"{CLIP}")}})])"#,
            planar_camera_id()
        ),
    );
    folder
}

fn camera_clip(project: &Path, path: &str, value: &str) {
    source_asset(
        project,
        "lens.anim.ron",
        CLIP,
        "nara.property-animation",
        &format!(
            r#"(duration_ns:1000000000,tracks:[(component:"{}",path:"{path}",keyframes:[(time_ns:0,value:{value})])])"#,
            planar_camera_id()
        ),
    );
}

#[test]
fn camera_migration_reparses_applies_and_converges() {
    use nara_scene::components::{CameraKind, CameraSource};
    let folder = camera_fixture();
    let root = folder.path();
    camera_clip(root, "viewport_height", "F32(120.)");
    let out = root.join("converted");
    let report = nara_project::workflow::stage_camera_migration(root, &out).unwrap();
    assert_eq!(
        report.files,
        ["assets/lens.anim.ron", "assets/main.scene.ron"]
    );
    let catalog = inspection_catalog(root, &mut Vec::new()).unwrap();
    let scene = SceneDocument::parse_with(
        &fs::read_to_string(out.join("assets/main.scene.ron")).unwrap(),
        catalog.components(),
    )
    .unwrap();
    let camera = scene.entities[0].typed::<CameraSource>().unwrap().unwrap();
    assert_eq!(
        (
            camera.pipeline,
            camera.enabled,
            camera.order,
            camera.orthographic_height
        ),
        (CameraKind::Flat2d, true, 3, Some(360.))
    );
    let clip = fs::read_to_string(out.join("assets/lens.anim.ron")).unwrap();
    assert!(clip.contains("orthographic_height") && clip.contains("120.0"));
    for path in report.files {
        fs::copy(out.join(&path), root.join(path)).unwrap();
    }
    let second = root.join("second");
    let report = nara_project::workflow::stage_camera_migration(root, &second).unwrap();
    assert!(report.files.is_empty() && !second.exists());
    assert_eq!(report.unchanged, 2);
}

#[test]
fn camera_migration_checks_sampled_values_before_publish() {
    let folder = camera_fixture();
    let root = folder.path();
    let out = root.join("converted");
    let reject = |file: &str| {
        let error = nara_project::workflow::stage_camera_migration(root, &out).unwrap_err();
        assert!(
            error.to_string().contains(file) && error.to_string().contains("track 0"),
            "{error}"
        );
        assert!(!out.exists());
    };
    for (path, value) in [
        ("active", "F32(1.)"),
        ("viewport_height", "F32(0.)"),
        ("viewport_height", "F32(-1.)"),
    ] {
        camera_clip(root, path, value);
        reject("lens.anim.ron");
    }
    camera_clip(root, "active", "Bool(true)");
    source_asset(
        root,
        "lens.timeline.ron",
        TIMELINE,
        "nara.timeline",
        &format!(
            r#"(version:1,duration:1.,tracks:[
        Property(target:EntityUuid("{OWNER}"),component_type:"{}",field_path:"viewport_height",keyframes:[
        (time_secs:0.,value:F32(1.),interpolation:Hermite((incoming:F32(0.),outgoing:F32(-16.)))),
        (time_secs:1.,value:F32(1.))])])"#,
            planar_camera_id()
        ),
    );
    reject("lens.timeline.ron");
}

#[test]
fn camera_migration_proves_delegated_root_instances_and_requires_clip_owners() {
    let folder = migration_project();
    let root = folder.path();
    let out = root.join("converted");
    let flat = planar_camera_id();
    let pbr = format!("nara.Camera{}Source", "3d");
    source_asset(
        root,
        "lens.prefab.ron",
        INNER,
        "nara.prefab",
        &format!(
            r#"Prefab(version:1,id:"{INNER}",entities:[(id:"{CHILD}",name:"Lens",components:{{"{flat}":()}})])"#
        ),
    );
    source_asset(
        root,
        "outer.prefab.ron",
        PREFAB,
        "nara.prefab",
        &format!(
            r#"Prefab(version:1,id:"{PREFAB}",entities:[(id:"{ABSENT}",name:"Delegate",prefab:"{INNER}")])"#
        ),
    );
    source_asset(
        root,
        "main.scene.ron",
        ENTRY,
        "nara.scene",
        &format!(
            r#"Scene(version:1,id:"{ENTRY}",entities:[(id:"{OWNER}",name:"Mount",prefab:"{PREFAB}",removed_components:["{flat}"],added_components:{{"{pbr}":()}})])"#
        ),
    );
    source_asset(
        root,
        "lens.timeline.ron",
        TIMELINE,
        "nara.timeline",
        &format!(
            r#"(version:1,duration:1.,tracks:[Property(target:EntityUuid("{CHILD}"),component_type:"{flat}",field_path:"active",keyframes:[(time_secs:0.,value:Bool(true))])])"#
        ),
    );
    let error = nara_project::workflow::stage_camera_migration(root, &out).unwrap_err();
    assert!(
        error.to_string().contains("unverified instance") && error.to_string().contains(OWNER),
        "{error}"
    );
    assert!(!out.exists());
    source_asset(
        root,
        "main.scene.ron",
        ENTRY,
        "nara.scene",
        &format!(
            r#"Scene(version:1,id:"{ENTRY}",entities:[(id:"{OWNER}",name:"Mount",prefab:"{PREFAB}")])"#
        ),
    );
    source_asset(
        root,
        "orphan.anim.ron",
        CLIP,
        "nara.property-animation",
        &format!(
            r#"(duration_ns:10,tracks:[(target_child:Some("{CHILD}"),component:"{flat}",path:"active",keyframes:[(time_ns:0,value:Bool(true))])])"#
        ),
    );
    let error = nara_project::workflow::stage_camera_migration(root, &out).unwrap_err();
    assert!(error.to_string().contains("unresolved binding"), "{error}");
    assert!(!out.exists());
}

#[test]
fn camera_clip_can_bind_through_the_enclosing_scene_only_when_all_mounts_resolve() {
    let folder = migration_project();
    let root = folder.path();
    let out = root.join("converted");
    let flat = planar_camera_id();
    source_asset(
        root,
        "player.prefab.ron",
        PREFAB,
        "nara.prefab",
        &format!(
            r#"Prefab(version:1,id:"{PREFAB}",entities:[(id:"{ABSENT}",name:"Player",components:{{"nara.AnimationSource":(clip:"{CLIP}")}})])"#
        ),
    );
    source_asset(
        root,
        "lens.anim.ron",
        CLIP,
        "nara.property-animation",
        &format!(
            r#"(duration_ns:10,tracks:[(target_child:Some("{CHILD}"),component:"{flat}",path:"active",keyframes:[(time_ns:0,value:Bool(true))])])"#
        ),
    );
    source_asset(
        root,
        "main.scene.ron",
        ENTRY,
        "nara.scene",
        &format!(
            r#"Scene(version:1,id:"{ENTRY}",entities:[(id:"{OWNER}",name:"Player",prefab:"{PREFAB}"),(id:"{CHILD}",name:"Lens",components:{{"{flat}":()}})])"#
        ),
    );
    assert_eq!(
        nara_project::workflow::stage_camera_migration(root, &out)
            .unwrap()
            .files
            .len(),
        2
    );
    source_asset(
        root,
        "missing.scene.ron",
        INNER,
        "nara.scene",
        &format!(
            r#"Scene(version:1,id:"{INNER}",entities:[(id:"{OWNER}",name:"Player",prefab:"{PREFAB}")])"#
        ),
    );
    let error =
        nara_project::workflow::stage_camera_migration(root, &root.join("second")).unwrap_err();
    assert!(error.to_string().contains("unresolved binding"), "{error}");
}

#[test]
fn camera_migration_preserves_external_animation_products_and_rejects_unsafe_output() {
    let folder = migration_project();
    let root = folder.path();
    source_asset(
        root,
        "main.scene.ron",
        ENTRY,
        "nara.scene",
        &format!(r#"Scene(version:1,id:"{ENTRY}",entities:[])"#),
    );
    let graph = format!(
        r#"AnimationGraph(root:Clip((clip:Product((source:"{INNER}",product:(kind:"subproduct",id:"{CLIP}"))))))"#
    );
    source_asset(
        root,
        "import.animgraph.ron",
        PREFAB,
        "nara.animation-graph",
        &graph,
    );
    let run = |out: &Path| nara_project::workflow::stage_camera_migration(root, out);
    for _ in 0..2 {
        let report = run(&root.join("safe")).unwrap();
        assert!(report.files.is_empty());
        assert_eq!(report.unchanged, 2);
    }
    assert_eq!(
        fs::read_to_string(root.join("assets/import.animgraph.ron")).unwrap(),
        graph
    );
    fs::write(root.join(".naraignore"), "staged/\n").unwrap();
    assert!(run(&root.join("assets/staged")).is_err());
    fs::create_dir_all(root.join("real/sub")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(root.join("real"), root.join("link")).is_err() {
        assert!(
            std::process::Command::new("cmd")
                .current_dir(root)
                .args(["/c", "mklink", "/J", "link", "real"])
                .status()
                .unwrap()
                .success()
        );
    }
    assert!(run(&root.join("link/sub/output")).is_err());
    assert!(!root.join("real/sub/output").exists());
}

#[test]
fn camera_migration_checks_variant_root_scope_and_joint_projection_samples() {
    let folder = migration_project();
    let root = folder.path();
    let out = root.join("converted");
    let camera = format!("nara.Camera{}Source", "3d");
    let lens = format!("nara.Projection{}Source", "3d");
    source_asset(
        root,
        "camera.prefab.ron",
        PREFAB,
        "nara.prefab",
        &format!(
            r#"Prefab(version:1,id:"{PREFAB}",entities:[(id:"{CHILD}",name:"Camera",components:{{"{camera}":(),"{lens}":(far:10.)}})])"#
        ),
    );
    source_asset(
        root,
        "variant.prefab.ron",
        INNER,
        "nara.prefab",
        &format!(
            r#"Prefab(version:1,id:"{INNER}",variant:(base_prefab:"{PREFAB}",overrides:{{"{lens}.near":0.5}}))"#
        ),
    );
    source_asset(
        root,
        "main.scene.ron",
        ENTRY,
        "nara.scene",
        &format!(
            r#"Scene(version:1,id:"{ENTRY}",entities:[(id:"{OWNER}",name:"Mount",prefab:"{INNER}")])"#
        ),
    );
    let timeline = |far: f32| {
        source_asset(
            root,
            "lens.timeline.ron",
            TIMELINE,
            "nara.timeline",
            &format!(
                r#"(version:1,duration:1.,tracks:[
        Property(target:EntityUuid("{CHILD}"),component_type:"{lens}",field_path:"near",keyframes:[(time_secs:0.,value:F32(8.))]),
        Property(target:EntityUuid("{CHILD}"),component_type:"{lens}",field_path:"far",keyframes:[(time_secs:0.,value:F32({far:?}))])])"#
            ),
        )
    };
    timeline(6.);
    let error = nara_project::workflow::stage_camera_migration(root, &out).unwrap_err();
    assert!(
        error.to_string().contains("track 1 far") && error.to_string().contains(OWNER),
        "{error}"
    );
    assert!(!out.exists());
    timeline(12.);
    let report = nara_project::workflow::stage_camera_migration(root, &out).unwrap();
    assert!(
        report
            .files
            .contains(&"assets/lens.timeline.ron".to_owned())
    );
}
