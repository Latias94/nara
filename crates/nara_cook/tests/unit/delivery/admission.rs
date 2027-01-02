use super::*;

#[test]
fn cook_validates_and_caches_referenced_audio_and_font() {
    use nara_reflect::{
        AssetReferenceDemand, ComponentFieldId, ComponentFieldPath, ComponentFieldSchema,
        ComponentValueShape,
    };

    const WAV: &[u8] = include_bytes!("../../fixtures/cue.wav");
    const FONT: &[u8] = include_bytes!("../../fixtures/NotoSansSC-Callsign.otf");
    let clip = "0193a100-1111-7000-8000-000000000011".parse().unwrap();
    let font = "0193a100-1111-7000-8000-000000000012".parse().unwrap();
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    let component = ComponentTypeId::new("fixture.Font");
    let version = ComponentSchemaVersion::ONE;
    let font_schema = ComponentSchema::new(component.clone(), "Font", version)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_postcard_codec()
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("font"),
            "font",
            ComponentFieldPath::from_fields(["font"]),
            ComponentValueShape::stable_asset_ref(AssetReferenceDemand::Immediate),
        )
        .with_capabilities([ComponentCapability::Scene, ComponentCapability::AssetRef])]);
    let audio_schema = AudioClipSource::type_schema().unwrap();
    let prefab_path = project.join("assets/node.prefab.ron");
    let mut prefab = SceneDocument::read(&prefab_path).unwrap();
    let components = &mut prefab.entities[0].components;
    components.insert(
        audio_schema.id().clone(),
        SceneComponent::known(
            audio_schema.version(),
            ComponentValue::map([("clip", ComponentValue::AssetReference(clip))]),
        ),
    );
    components.insert(
        component,
        SceneComponent::known(
            version,
            ComponentValue::map([("font", ComponentValue::AssetReference(font))]),
        ),
    );
    let catalog = ComponentSchemaCatalog::from_components([font_schema, audio_schema]).unwrap();
    finish_refresh(
        project,
        ExitStatus::from_raw(0),
        catalog.to_json_string().unwrap().as_bytes(),
        || false,
    )
    .unwrap();
    prefab
        .write_with(&prefab_path, catalog.components())
        .unwrap();
    for (name, id, importer, bytes) in [
        ("pickup.wav", clip, "nara.audio", WAV),
        ("regular.ttf", font, "nara.font", FONT),
    ] {
        fs::write(project.join("assets").join(name), bytes).unwrap();
        fs::write(
            project.join("assets").join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let first = cook().unwrap();
    assert_eq!((first.assets, first.cache_misses), (6, 6));
    let bytes = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    let audio = archive.read_kind(clip, NpakEntryKind::Audio).unwrap();
    assert_eq!(&audio[..4], b"NAUD");
    assert_eq!(&audio[24..], WAV);
    assert_eq!(
        archive.entry(font).unwrap().compression,
        NpakCompression::Lz4
    );
    assert_eq!(archive.read_kind(font, NpakEntryKind::Font).unwrap(), FONT);
    let repeat = cook().unwrap();
    assert_eq!((repeat.cache_hits, repeat.cache_misses), (6, 0));
    assert_eq!(fs::read(&repeat.archive).unwrap(), bytes);

    let sidecar = project.join("assets/pickup.wav.meta");
    let original = fs::read_to_string(&sidecar).unwrap();
    for wrong_importer in ["nara.raw", "nara.prefab", "fixture.audio"] {
        fs::write(&sidecar, original.replace("nara.audio", wrong_importer)).unwrap();
        let error = cook().unwrap_err();
        match wrong_importer {
            "nara.raw" => assert!(matches!(error, DeliveryError::WrongProductKind {
                reference, expected: NpakEntryKind::Audio, actual: NpakEntryKind::Raw, ..
            } if reference.source_id() == clip)),
            _ => assert!(
                matches!(error.root_error(), DeliveryError::Asset { id, path, .. }
                if *id == clip && path == "assets/pickup.wav")
            ),
        }
        assert_eq!(fs::read(&repeat.archive).unwrap(), bytes);
    }
    fs::write(sidecar, original).unwrap();
    assert_eq!(cook().unwrap().cache_hits, 6);

    for (id, path, original) in [
        (clip, "assets/pickup.wav", WAV),
        (font, "assets/regular.ttf", FONT),
    ] {
        fs::write(project.join(path), b"invalid media").unwrap();
        let error = cook().unwrap_err();
        assert!(
            matches!(error.root_error(), DeliveryError::Asset { id: failed, .. } if *failed == id),
            "{error}"
        );
        assert_eq!(fs::read(&repeat.archive).unwrap(), bytes);
        fs::write(project.join(path), original).unwrap();
    }
}

#[test]
fn offline_cook_prefers_the_matching_release_catalog_regardless_of_mtime() {
    let component_id = ComponentTypeId::new("fixture.Marker");
    let version = ComponentSchemaVersion(2);
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    fs::write(project.join("Cargo.toml"), "[package]\nname = 'fixture'\n").unwrap();
    fs::create_dir_all(project.join("src/bin")).unwrap();
    fs::write(project.join("src/bin/nara_schema.rs"), "fn main() {}\n").unwrap();
    let release_cache = project.join(schema_cache_path(
        ExportTarget::Host,
        "fixture",
        "game",
        &[],
    ));
    let other_release_cache = project.join(schema_cache_path(
        ExportTarget::Host,
        "fixture",
        "game",
        &["other"],
    ));
    let dev_cache = project.join(SCHEMA_CACHE_PATH);

    let fresh = ComponentSchemaCatalog::from_components([ComponentSchema::new(
        component_id.clone(),
        "Marker",
        version,
    )
    .with_capabilities(ComponentCapability::SCENE_AUTHORING)
    .with_postcard_codec()])
    .unwrap();
    let fresh_json = fresh.to_json_string().unwrap();
    fs::create_dir_all(ProjectWorkspaceLayout::new(project).schema_dir()).unwrap();
    fs::write(other_release_cache, &fresh_json).unwrap();
    let scene_path = project.join("assets/entry.scene.ron");
    let mut scene = SceneDocument::read(&scene_path).unwrap();
    scene.entities[0].components.insert(
        component_id.clone(),
        SceneComponent::known(version, ComponentValue::Map(Default::default())),
    );
    scene.write_with(&scene_path, fresh.components()).unwrap();
    let cook = || {
        cook_project(
            project,
            ProjectTrust::Untrusted,
            || false,
            |_| {
                panic!("offline Cook must not run a build");
            },
        )
    };
    assert!(matches!(
        cook(),
        Err(DeliveryError::MissingComponentSchema { component, version: 2, .. })
            if component == component_id.as_str()
    ));

    finish_refresh(
        project,
        ExitStatus::from_raw(0),
        fresh_json.as_bytes(),
        || false,
    )
    .unwrap();
    let report = cook().unwrap();
    assert_eq!(report.assets, 4);

    let dev = ComponentSchemaCatalog::default();
    fs::write(&release_cache, &fresh_json).unwrap();
    fs::write(&dev_cache, dev.to_json_string().unwrap()).unwrap();
    let set_modified = |path: &Path, time| {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    };
    let timestamp = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    set_modified(&release_cache, timestamp);
    for dev_time in [timestamp, timestamp + Duration::from_secs(4)] {
        set_modified(&dev_cache, dev_time);
        assert_eq!(cook().unwrap().cache_hits, 4);
    }
    assert_eq!(read_schema_cache(project).unwrap(), Some(dev));

    fs::write(&dev_cache, b"invalid JSON").unwrap();
    assert_eq!(cook().unwrap().cache_hits, 4);
    fs::write(&dev_cache, fresh_json).unwrap();
    fs::write(&release_cache, b"invalid JSON").unwrap();
    assert!(matches!(
        cook(),
        Err(DeliveryError::SchemaCache(
            SchemaCacheError::InvalidCatalog(_)
        ))
    ));
}

#[test]
fn portable_bake_importer_accepts_stock_hdr_image_for_cross_target_baked_scenes() {
    use crate::baked_scene::{
        BakeDependencies, BakeDependency, BakeInput, BakeLightingMode, BakeRecipe,
        BakedSceneFreshness, SceneFreshness, freshness_filename,
    };
    use crate::source::{Inspection, baked_scene_id};
    use nara_asset::{AssetImporter, AssetSourcePath, ImportContext, ImportedBundle};

    let stock = stock_importers().unwrap();
    assert!(portable_bake_importer(
        stock.get(nara_asset::HDR_IMAGE_IMPORTER).unwrap()
    ));

    assert!(portable_bake_importer(
        stock.get(nara_asset::IMAGE_IMPORTER).unwrap()
    ));
    #[cfg(feature = "baozi-importer")]
    assert!(portable_bake_importer(
        stock.get(nara_asset::MODEL_IMPORTER).unwrap()
    ));

    // A non-stock adapter overriding the same ID is not treated as portable.
    struct CustomHdr;
    impl AssetImporter for CustomHdr {
        fn id(&self) -> &str {
            nara_asset::HDR_IMAGE_IMPORTER
        }
        fn version(&self) -> &str {
            "custom.hdr.v1"
        }
        fn import(
            &self,
            _: &[u8],
            _: &ImportContext<'_>,
        ) -> Result<ImportedBundle, nara_asset::ImportError> {
            unreachable!()
        }
    }
    assert!(!portable_bake_importer(&CustomHdr));

    // End-to-end cross-target freshness check: a baked scene with an HDR environment dependency
    // baked on another target stays Fresh when cooked for the local host (or Web) target.
    const AUTHORED_ID: &str = "0193a100-1111-7000-8000-000000000201";
    const HDR_ID: &str = "0193a100-1111-7000-8000-000000000202";
    let authored_id: AssetId = AUTHORED_ID.parse().unwrap();
    let baked_id = baked_scene_id(authored_id).unwrap();
    let hdr_id: AssetId = HDR_ID.parse().unwrap();

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();

    let mut hdr_bytes = b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y 1 +X 2\n".to_vec();
    hdr_bytes.extend_from_slice(&[128, 64, 32, 132, 128, 128, 128, 128]);
    let hdr_meta =
        format!(r#"AssetMeta(id: "{HDR_ID}", importer: "nara.hdr-image", settings: ())"#);
    fs::write(assets.join("env.hdr"), &hdr_bytes).unwrap();
    fs::write(assets.join("env.hdr.meta"), &hdr_meta).unwrap();

    let authored_doc = SceneDocument::new(AUTHORED_ID.parse().unwrap());
    let authored_path = assets.join("level.scene.ron");
    authored_doc.write(&authored_path).unwrap();
    let authored_bytes = fs::read(&authored_path).unwrap();
    let authored_meta =
        format!(r#"AssetMeta(id: "{AUTHORED_ID}", importer: "nara.scene", settings: ())"#);
    fs::write(assets.join("level.scene.ron.meta"), &authored_meta).unwrap();

    let schemas = scene_schemas(&Default::default()).unwrap();
    let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
    let cooked_scene = nara_scene::cook::cook_flattened_scene(&authored_doc, &catalog).unwrap();
    fs::write(assets.join("level.baked.nscn"), &cooked_scene.bytes).unwrap();
    fs::write(
        assets.join("level.baked.nscn.meta"),
        format!(
            r#"AssetMeta(id: "{baked_id}", importer: "nara.baked-scene", settings: (authored_scene: "{authored_id}", freshness: true))"#
        ),
    )
    .unwrap();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'PortableHdrBake'\nversion = '0.1.0'\n[delivery]\nscenes = ['{baked_id}']\n"
        ),
    )
    .unwrap();

    let mut deps = BakeDependencies::default();
    deps.record(BakeDependency {
        path: AssetSourcePath::new("assets/env.hdr").unwrap(),
        asset_id: hdr_id,
        digest: Some(hash::hash_bytes(&hdr_bytes).to_hex().to_string()),
        sidecar_digest: hash::hash_bytes(hdr_meta.as_bytes()).to_hex().to_string(),
        input: BakeInput::Imported {
            importer_version: stock
                .get(nara_asset::HDR_IMAGE_IMPORTER)
                .unwrap()
                .version()
                .to_owned(),
            import_target: "wasm32-unknown-unknown".into(),
        },
    })
    .unwrap();
    let index = Inspection::open(project).unwrap();
    let authored_asset = index.resolve("assets/level.scene.ron").unwrap();
    let freshness = BakedSceneFreshness::new(
        (authored_asset, hash::hash_bytes(&authored_bytes)),
        &authored_doc,
        &catalog,
        deps,
        BakeRecipe {
            mode: BakeLightingMode::Indirect,
            directional: false,
            samples: 1,
            bounces: 1,
            atlas_size: 64,
        },
        &cooked_scene.bytes,
        false,
    )
    .unwrap();
    let manifest_bytes = freshness.encode(baked_id).unwrap();
    let manifest_path = assets.join(freshness_filename(baked_id));
    fs::write(&manifest_path, manifest_bytes).unwrap();
    assert!(manifest_path.is_file());

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert_eq!(report.delivery_scenes.len(), 1);
    assert_eq!(report.delivery_scenes[0].freshness, SceneFreshness::Fresh);
}
