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
