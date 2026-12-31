use std::fs;

use nara_asset::cooked::{NpakArchive, NpakEntryKind};
use nara_cook::{
    delivery::{DeliveryError, cook_project, cook_project_with_importers, default_importers},
    process::ProjectTrust,
    source::inspection_catalog,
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
fn cook_preserves_nested_spatial_overrides_and_invalidates_changed_prefabs() {
    let folder = tempfile::tempdir().unwrap();
    let project = folder.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("nara.toml"),
        format!("[project]\nname = 'Spatial fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{ENTRY}']\nassets = ['{CLIP}']\n"),
    )
    .unwrap();
    let mount: EntityUuid = "0513a100-1111-7000-8000-000000000001".parse().unwrap();
    let sprite: EntityUuid = "0513a100-1111-7000-8000-000000000002".parse().unwrap();
    let delegated: EntityUuid = "0513a100-1111-7000-8000-000000000003".parse().unwrap();
    let pose = format!(
        r#"Prefab(version: 1, id: "{INNER}", entities: [(id: "{sprite}",
        name: "Sprite", components: {{"nara.Transform": (translation: (4.0, 5.0, 0.0)),
            "nara.RenderOrder2d": (), "nara.OriginExempt": ()}})])"#
    );
    let outer = format!(
        r#"Prefab(version: 1, id: "{PREFAB}", entities: [(id: "{delegated}",
        name: "Delegated", prefab: "{INNER}")])"#
    );
    let scene = format!(
        r#"Scene(version: 1, id: "{ENTRY}", entities: [(id: "{mount}",
        name: "Mount", prefab: "{PREFAB}", overrides: {{"nara.RenderOrder2d.sub_order": 2.5}})])"#
    );
    let clip = r#"(duration_ns: 10, tracks: [
            (component: "nara.RenderOrder2d", path: "sub_order", keyframes: [(time_ns: 0, value: F32(1.5))]),
            (component: "nara.Transform", path: "scale.x", keyframes: [(time_ns: 0, value: F32(1.2))]),
            (component: "nara.Transform", path: "scale.y", keyframes: [(time_ns: 0, value: F32(1.3))])
        ])"#;
    for (name, id, importer, text) in [
        ("main.scene.ron", ENTRY, "nara.scene", scene.as_str()),
        ("outer.prefab.ron", PREFAB, "nara.prefab", &outer),
        ("sprite.prefab.ron", INNER, "nara.prefab", &pose),
        ("depth.anim.ron", CLIP, "nara.property-animation", clip),
    ] {
        fs::write(assets.join(name), text).unwrap();
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#,),
        )
        .unwrap();
    }
    let schemas = inspection_catalog(project, &mut Vec::new()).unwrap();
    let mut prefab = SceneDocument::parse_with(&pose, schemas.components()).unwrap();
    let scene = SceneDocument::parse_with(&scene, schemas.components()).unwrap();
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
