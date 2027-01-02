use super::*;

#[test]
fn cook_checks_manifest_labels_against_the_builtin_collision_width() {
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("nara.toml"),
        "[project]\nname = 'Bit labels'\nversion = '0.1.0'\n[delivery]\n[bitmasks.collision_layers]\n32 = 'Too wide'\n",
    ).unwrap();
    let result = cook_project(project.path(), ProjectTrust::Untrusted, || false, |_| {});
    assert!(
        matches!(result, Err(DeliveryError::BitmaskLabels(BitmaskLabelError { registry, bit: 32, width: 32 })) if registry == "collision_layers")
    );
}

#[test]
fn default_registry_uses_the_authoring_table_for_registered_and_reserved_suffixes() {
    use nara_asset::{
        self as asset, AssetSourcePath, SuffixClassification, classify_authoring_suffix,
    };

    let registry = default_importers().unwrap();
    let adapters = [
        (
            asset::ANIMATION_GRAPH_IMPORTER,
            asset::ANIMATION_GRAPH_EXTENSIONS,
        ),
        (asset::AUDIO_IMPORTER, asset::AUDIO_EXTENSIONS),
        (asset::AUDIO_MIX_IMPORTER, asset::AUDIO_MIX_EXTENSIONS),
        (asset::DATA_TABLE_IMPORTER, asset::DATA_TABLE_EXTENSIONS),
        (asset::DIALOGUE_IMPORTER, asset::DIALOGUE_EXTENSIONS),
        (asset::QUEST_IMPORTER, asset::QUEST_EXTENSIONS),
        (asset::FONT_IMPORTER, asset::FONT_EXTENSIONS),
        (asset::HDR_IMAGE_IMPORTER, asset::HDR_IMAGE_EXTENSIONS),
        (asset::HEIGHTFIELD_IMPORTER, asset::HEIGHTFIELD_EXTENSIONS),
        (asset::LOCALIZATION_IMPORTER, asset::LOCALIZATION_EXTENSIONS),
        (asset::MATERIAL_2D_IMPORTER, asset::MATERIAL_2D_EXTENSIONS),
        (asset::MESH_2D_IMPORTER, asset::MESH_2D_EXTENSIONS),
        (asset::TILESET_IMPORTER, asset::TILESET_EXTENSIONS),
        (asset::TIMELINE_IMPORTER, asset::TIMELINE_EXTENSIONS),
        (
            asset::SPRITE_ANIMATION_IMPORTER,
            asset::SPRITE_ANIMATION_EXTENSIONS,
        ),
        (
            asset::PROPERTY_ANIMATION_IMPORTER,
            asset::PROPERTY_ANIMATION_EXTENSIONS,
        ),
        (asset::NAV_MESH_2D_IMPORTER, asset::NAV_MESH_2D_EXTENSIONS),
        (asset::NAV_MESH_3D_IMPORTER, asset::NAV_MESH_3D_EXTENSIONS),
        (asset::SHADER_2D_IMPORTER, asset::SHADER_2D_EXTENSIONS),
        (
            asset::POST_PROCESS_SHADER_IMPORTER,
            asset::POST_PROCESS_SHADER_EXTENSIONS,
        ),
        (
            asset::COMPUTE_SHADER_IMPORTER,
            asset::COMPUTE_SHADER_EXTENSIONS,
        ),
        (asset::SHADER_3D_IMPORTER, asset::SHADER_3D_EXTENSIONS),
        (
            asset::FRET_DOCUMENT_IMPORTER,
            asset::FRET_DOCUMENT_EXTENSIONS,
        ),
        (asset::FRET_ATLAS_IMPORTER, asset::FRET_ATLAS_EXTENSIONS),
        (asset::FRET_SHADER_IMPORTER, asset::FRET_SHADER_EXTENSIONS),
    ];
    assert_eq!(
        registry.get(asset::IMAGE_IMPORTER).unwrap().extensions(),
        &["png", "jpg", "jpeg", "webp"]
    );
    for (id, suffixes) in adapters {
        assert_eq!(registry.get(id).unwrap().extensions(), suffixes, "{id}");
    }
    #[cfg(feature = "baozi-importer")]
    assert_eq!(
        registry.get(asset::MODEL_IMPORTER).unwrap().extensions(),
        asset::MODEL_EXTENSIONS
    );

    for (importer_id, suffixes) in adapters.into_iter().chain([
        (asset::IMAGE_IMPORTER, asset::IMAGE_EXTENSIONS),
        (asset::SCENE_IMPORTER, asset::SCENE_EXTENSIONS),
        (asset::PREFAB_IMPORTER, asset::PREFAB_EXTENSIONS),
        (asset::MODEL_IMPORTER, asset::MODEL_EXTENSIONS),
        (asset::MATERIAL_3D_IMPORTER, asset::MATERIAL_3D_EXTENSIONS),
        (asset::SHADER_LIB_IMPORTER, asset::SHADER_LIB_EXTENSIONS),
    ]) {
        for &suffix in suffixes {
            let path =
                AssetSourcePath::new(format!("assets/sample.{}", suffix.to_ascii_uppercase()))
                    .unwrap();
            assert!(
                matches!(
                    classify_authoring_suffix(&path),
                    Some(SuffixClassification::Importer { suffix: matched, importer, .. })
                        if matched == suffix && importer == importer_id
                ),
                "{path}"
            );
            assert_eq!(
                registry.match_importer_for_path(&path),
                Some((suffix, importer_id)),
                "{path}"
            );
            assert_eq!(
                registry.importer_for_path(&path),
                Some(importer_id),
                "{path}"
            );
        }
    }
    for filename in ["binary.bin", "text.PO", "data.CSV"] {
        let path = AssetSourcePath::new(filename).unwrap();
        assert_eq!(registry.importer_for_path(&path), None, "{path}");
    }
    assert!(registry.get(asset::SHADER_LIB_IMPORTER).is_none());
}

#[test]
fn scan_registry_and_cook_agree_on_suffixes_and_explicit_sidecars() {
    use nara_asset::{
        AssetScanError, AssetSourcePath, MATERIAL_2D_IMPORTER, ProjectAssetDatabase,
        SHADER_2D_IMPORTER, SPRITE_ANIMATION_IMPORTER,
    };

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let automatic = [
        (
            "Hook.2D.WeSL",
            "2d.wesl",
            SHADER_2D_IMPORTER,
            NpakEntryKind::Shader2d,
            VALID_SHADER,
        ),
        (
            "Actor.Flipbook.RON",
            "flipbook.ron",
            SPRITE_ANIMATION_IMPORTER,
            NpakEntryKind::SpriteAnimation,
            r#"(clips: [(name: "idle", mode: Once, frames: [(min: (0.0, 0.0), size: (1.0, 1.0), duration_ns: 100000000)])])"#,
        ),
        (
            "Paint.Mat2D.RoN",
            "mat2d.ron",
            MATERIAL_2D_IMPORTER,
            NpakEntryKind::Material2d,
            "",
        ),
    ];
    let explicit = [
        (
            "Items.CsV",
            "csv",
            "nara.csv-table",
            NpakEntryKind::DataTable,
            PNG,
            r#"(table_id: "items", primary_key: "id")"#,
            "id,cost\n1,35\n",
        ),
        (
            "Menu.PO",
            "po",
            "nara.po-loc",
            NpakEntryKind::LocalizationCatalog,
            UNUSED,
            r#"(locale: "es")"#,
            "msgid \"open\"\nmsgstr \"Abrir\"\n",
        ),
    ];
    let paths: Vec<_> = automatic
        .iter()
        .map(|row| row.0)
        .chain(explicit.iter().map(|row| row.0))
        .collect();
    fs::write(
        project.join("nara.toml"),
        format!("[project]\nname = 'Suffix fixture'\nversion = '0.1.0'\n[delivery]\nassets = {paths:?}\n"),
    )
    .unwrap();

    let registry = default_importers().unwrap();
    let path = |name| AssetSourcePath::new(format!("assets/{name}")).unwrap();
    for (name, suffix, importer, _, source) in automatic {
        fs::write(assets.join(name), source).unwrap();
        assert_eq!(
            registry.match_importer_for_path(&path(name)),
            Some((suffix, importer))
        );
    }
    for (name, _, _, _, _, _, source) in explicit {
        fs::write(assets.join(name), source).unwrap();
        assert_eq!(registry.match_importer_for_path(&path(name)), None);
    }
    let roots = [AssetSourcePath::new("assets").unwrap()];
    let scan =
        ProjectAssetDatabase::discover_sidecars(project, &roots, &Default::default(), &registry)
            .unwrap();
    assert_eq!(scan.errors.len(), explicit.len());
    for (name, _, importer, _, _) in automatic {
        let source = path(name);
        let meta = scan
            .database
            .record_for_path(&source)
            .unwrap()
            .meta()
            .unwrap();
        assert_eq!(meta.importer(), importer, "{source}");
    }
    let shader = scan
        .database
        .record_for_path(&path(automatic[0].0))
        .unwrap()
        .stable_id();
    fs::write(
        assets.join(automatic[2].0),
        format!(
            r#"Material2d(shader: "{shader}", parameters: {{"color": Vec4((1.0,1.0,1.0,1.0))}})"#
        ),
    )
    .unwrap();

    let cook = || {
        cook_project_with_importers(
            project,
            ProjectTrust::Untrusted,
            registry.clone(),
            || false,
            |_| {},
        )
    };
    for (name, suffix, importer, _, id, settings, _) in explicit {
        assert!(matches!(
            cook(),
            Err(DeliveryError::Project(nara_cook::project::ProjectCheckError::UnknownDeliveryAsset { reference, .. }))
                if reference.to_string() == name
        ));
        let source = path(name);
        assert!(scan.database.record_for_path(&source).is_none());
        assert!(scan.errors.iter().any(|error| matches!(error,
            AssetScanError::AmbiguousImporter { path, suffix: actual, .. } if path == &source && *actual == suffix
        )));
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: {settings})"#),
        )
        .unwrap();
    }

    let database = ProjectAssetDatabase::scan_with_importers(
        project,
        &roots,
        nara_asset::AssetScanMode::ReadOnly,
        &registry,
    )
    .unwrap();
    let archive = NpakArchive::open(cook().unwrap().archive).unwrap();
    for (name, importer, kind) in automatic
        .into_iter()
        .map(|(name, _, importer, kind, _)| (name, importer, kind))
        .chain(
            explicit
                .into_iter()
                .map(|(name, _, importer, kind, ..)| (name, importer, kind)),
        )
    {
        let source = path(name);
        let record = database.record_for_path(&source).unwrap();
        assert_eq!(
            registry.resolve(record.meta().unwrap()).unwrap().id(),
            importer,
            "{source}"
        );
        assert!(
            archive.read_kind(record.stable_id(), kind).is_ok(),
            "{source}"
        );
    }
}

#[test]
fn cook_includes_additional_asset_roots_and_caches_them() {
    const FONT: &[u8] = include_bytes!("../../fixtures/NotoSansSC-Callsign.otf");
    const FONT_ID: &str = "0193a100-1111-7000-8000-000000000031";
    const LICENSE: &[u8] = b"Fixture font license\n";
    const LICENSE_ID: &str = "0193a100-1111-7000-8000-000000000032";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    let root = project.join("assets");
    for (name, id, importer, bytes) in [
        ("regular.ttf", FONT_ID, "nara.font", FONT),
        ("license.txt", LICENSE_ID, "nara.raw", LICENSE),
    ] {
        fs::write(root.join(name), bytes).unwrap();
        fs::write(
            root.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let manifest_path = project.join("nara.toml");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    fs::write(
        &manifest_path,
        format!("{manifest}assets = ['{LICENSE_ID}', '{FONT_ID}', '{MATERIAL}', '{FONT_ID}']\n"),
    )
    .unwrap();

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let first = cook().unwrap();
    assert_eq!(
        (first.assets, first.cache_hits, first.cache_misses),
        (6, 0, 6)
    );
    let bytes = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    let font = FONT_ID.parse().unwrap();
    let license = LICENSE_ID.parse().unwrap();
    assert_eq!(archive.read_kind(font, NpakEntryKind::Font).unwrap(), FONT);
    assert_eq!(
        archive.read_kind(license, NpakEntryKind::Raw).unwrap(),
        LICENSE
    );
    assert!(archive.entry(UNUSED.parse().unwrap()).is_none());

    fs::write(
        &manifest_path,
        format!("{manifest}assets = ['{FONT_ID}', '{LICENSE_ID}']\n"),
    )
    .unwrap();
    let warm = cook().unwrap();
    assert_eq!((warm.assets, warm.cache_hits, warm.cache_misses), (6, 6, 0));
    assert_eq!(fs::read(&warm.archive).unwrap(), bytes);

    fs::write(&manifest_path, manifest.replace(ENTRY, LICENSE_ID)).unwrap();
    assert!(matches!(
        cook(),
        Err(DeliveryError::WrongProductKind { reference, expected: NpakEntryKind::Scene, actual: NpakEntryKind::Raw, .. })
            if reference.source_id() == license
    ));
    assert_eq!(fs::read(&warm.archive).unwrap(), bytes);
}

#[test]
fn cook_admits_unused_files_without_writing_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    fs::write(project.join("Cargo.toml"), "[package]\nname = 'fixture'\n").unwrap();
    let source = project.join("assets/unused.txt");
    let sidecar = source.with_file_name("unused.txt.meta");
    fs::remove_file(&sidecar).unwrap();
    let cook = |trust| cook_project(project, trust, || false, |_| panic!("unexpected build"));

    for trust in [ProjectTrust::Trusted, ProjectTrust::Untrusted] {
        let report = cook(trust).unwrap();
        assert_eq!(report.assets, 4);
        assert!(!sidecar.exists());
        assert_eq!(fs::read(&source).unwrap(), b"unused");
    }

    let manifest = project.join("nara.toml");
    let delivery = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        format!("{delivery}boot_assets = ['unused.txt']\n"),
    )
    .unwrap();
    assert!(matches!(
        cook(ProjectTrust::Trusted),
        Err(DeliveryError::Project(
            ProjectCheckError::UnknownDeliveryAsset { .. }
        ))
    ));
    assert!(!sidecar.exists());
}

#[test]
fn cook_delivers_hdr_narrative_and_tileset_companion_surface_maps() {
    use nara_asset::{
        image::{ImageAsset, ImageColorSpace, ImageFormat, encode_rgba8_png},
        tilemap::TileSetAsset,
    };
    use nara_narrative::{DialogueGraphAsset, QuestCatalogAsset};

    const HDR_ID: &str = "0193a100-1111-7000-8000-000000000101";
    const DLG_ID: &str = "0193a100-1111-7000-8000-000000000102";
    const QUEST_ID: &str = "0193a100-1111-7000-8000-000000000103";
    const TILESET_ID: &str = "0193a100-1111-7000-8000-000000000104";
    const ALBEDO_ID: &str = "0193a100-1111-7000-8000-000000000105";
    const NORMAL_ID: &str = "0193a100-1111-7000-8000-000000000106";
    const SPEC_ID: &str = "0193a100-1111-7000-8000-000000000107";
    const MASK_ID: &str = "0193a100-1111-7000-8000-000000000108";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();

    // Minimal valid 2x1 Radiance RGBE .hdr with radiance > 1.0 (R=8.0, G=4.0, B=2.0).
    // RGBE: mantissa = val / 2^(e-128) * 256 -> for e=132 (2^4=16): R=128, G=64, B=32, E=132.
    let mut hdr_bytes = b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y 1 +X 2\n".to_vec();
    hdr_bytes.extend_from_slice(&[128, 64, 32, 132, 128, 128, 128, 128]);
    fs::write(assets.join("sky.hdr"), &hdr_bytes).unwrap();
    fs::write(
        assets.join("sky.hdr.meta"),
        format!(r#"AssetMeta(id: "{HDR_ID}", importer: "nara.hdr-image", settings: ())"#),
    )
    .unwrap();

    let dlg_ron = r#"(
    version: 1,
    graph_id: "cook.intro",
    entry_node: "start",
    nodes: [
        (id: "start", kind: Line(speaker_key: None, text_key: "dlg.hello", args: [], plural_count: None, next: "done")),
        (id: "done", kind: End),
    ],
)"#;
    fs::write(assets.join("intro.dialogue.ron"), dlg_ron).unwrap();
    fs::write(
        assets.join("intro.dialogue.ron.meta"),
        format!(r#"AssetMeta(id: "{DLG_ID}", importer: "nara.dialogue", settings: ())"#),
    )
    .unwrap();

    let quest_ron = r#"(
    version: 1,
    catalog_id: "cook.quests",
    quests: [
        (
            quest_id: "q.escape",
            title_key: "quest.escape.title",
            description_key: "quest.escape.desc",
            stages: [
                (
                    stage_id: "s1",
                    title_key: "quest.escape.s1",
                    objectives: [
                        (objective_id: "o1", description_key: "quest.escape.o1", target_count: 1),
                    ],
                ),
            ],
        ),
    ],
)"#;
    fs::write(assets.join("main.quest.ron"), quest_ron).unwrap();
    fs::write(
        assets.join("main.quest.ron.meta"),
        format!(r#"AssetMeta(id: "{QUEST_ID}", importer: "nara.quest", settings: ())"#),
    )
    .unwrap();

    let png_4x4 = encode_rgba8_png(4, 4, &[128, 128, 255, 255].repeat(16)).unwrap();
    let png_8x8 = encode_rgba8_png(8, 8, &[128, 128, 255, 255].repeat(64)).unwrap();
    for (file, id, srgb) in [
        ("tiles.png", ALBEDO_ID, true),
        ("tiles_n.png", NORMAL_ID, false),
        ("tiles_s.png", SPEC_ID, false),
        ("tiles_m.png", MASK_ID, false),
    ] {
        fs::write(assets.join(file), &png_4x4).unwrap();
        fs::write(
            assets.join(format!("{file}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "nara.image", settings: (srgb: {srgb}))"#),
        )
        .unwrap();
    }
    let tileset_ron = format!(
        r#"TileSet(
    image: "{ALBEDO_ID}",
    maps: (
        normal_map: Some("{NORMAL_ID}"),
        specular_roughness_map: Some("{SPEC_ID}"),
        mask_map: Some("{MASK_ID}"),
    ),
    layout: (tile_size: (4.0, 4.0), columns: 1, rows: 1),
    tiles: [()],
)"#
    );
    fs::write(assets.join("ground.tileset.ron"), tileset_ron).unwrap();
    fs::write(
        assets.join("ground.tileset.ron.meta"),
        format!(r#"AssetMeta(id: "{TILESET_ID}", importer: "nara.tileset", settings: ())"#),
    )
    .unwrap();

    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Wave107'\nversion = '0.1.0'\n[delivery]\nassets = ['{HDR_ID}', '{DLG_ID}', '{QUEST_ID}', '{TILESET_ID}']\n"
        ),
    )
    .unwrap();

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    let cooked_hdr = ImageAsset::from_cooked(
        &archive
            .read_kind(HDR_ID.parse().unwrap(), NpakEntryKind::Image)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cooked_hdr.format(), ImageFormat::Rgba16Float);
    assert_eq!(cooked_hdr.color_space(), ImageColorSpace::Linear);

    let cooked_dlg = DialogueGraphAsset::from_cooked(
        &archive
            .read_kind(DLG_ID.parse().unwrap(), NpakEntryKind::Dialogue)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cooked_dlg.graph_id(), "cook.intro");

    let cooked_quest = QuestCatalogAsset::from_cooked(
        &archive
            .read_kind(QUEST_ID.parse().unwrap(), NpakEntryKind::Quest)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cooked_quest.catalog_id(), "cook.quests");

    let cooked_ts = TileSetAsset::from_cooked(
        &archive
            .read_kind(TILESET_ID.parse().unwrap(), NpakEntryKind::TileSet)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cooked_ts.maps.normal_map, Some(NORMAL_ID.parse().unwrap()));
    assert_eq!(
        cooked_ts.maps.specular_roughness_map,
        Some(SPEC_ID.parse().unwrap())
    );
    assert_eq!(cooked_ts.maps.mask_map, Some(MASK_ID.parse().unwrap()));
    assert!(archive.entry(NORMAL_ID.parse().unwrap()).is_some());
    assert!(archive.entry(SPEC_ID.parse().unwrap()).is_some());
    assert!(archive.entry(MASK_ID.parse().unwrap()).is_some());
    drop(archive);

    // Reject sRGB companion normal map.
    fs::write(
        assets.join("tiles_n.png.meta"),
        format!(r#"AssetMeta(id: "{NORMAL_ID}", importer: "nara.image", settings: (srgb: true))"#),
    )
    .unwrap();
    let srgb_err = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(
        srgb_err.to_string().contains("Linear"),
        "expected Linear color space diagnostic, got: {srgb_err}"
    );

    // Restore Linear and reject mismatched companion map extent.
    fs::write(
        assets.join("tiles_n.png.meta"),
        format!(r#"AssetMeta(id: "{NORMAL_ID}", importer: "nara.image", settings: (srgb: false))"#),
    )
    .unwrap();
    fs::write(assets.join("tiles_n.png"), &png_8x8).unwrap();
    let extent_err = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(
        extent_err
            .to_string()
            .contains("does not match albedo extent"),
        "expected extent mismatch diagnostic, got: {extent_err}"
    );

    // Restore 4x4 normal map and verify TileSurfaceMapRole::Mask rejects RGB-only Etc2Rgb8
    // (which drops LightMaskChannel2d::A) while accepting Etc2Rgba8.
    fs::write(assets.join("tiles_n.png"), &png_4x4).unwrap();
    fs::write(
        assets.join("tiles_m.png.meta"),
        format!(
            r#"AssetMeta(id: "{MASK_ID}", importer: "nara.image", settings: (srgb: false, compression: Etc2Rgb8))"#
        ),
    )
    .unwrap();
    let etc2_rgb_err =
        cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(
        etc2_rgb_err.to_string().contains("lacks required channels"),
        "expected missing alpha channel rejection for Mask Etc2Rgb8, got: {etc2_rgb_err}"
    );
    fs::write(
        assets.join("tiles_m.png.meta"),
        format!(
            r#"AssetMeta(id: "{MASK_ID}", importer: "nara.image", settings: (srgb: false, compression: Etc2Rgba8))"#
        ),
    )
    .unwrap();
    cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
}
