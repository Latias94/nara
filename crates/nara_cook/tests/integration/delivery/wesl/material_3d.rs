use super::*;

#[test]
fn cook_imports_3d_wgsl_and_wesl_and_invalidates_settings_and_helpers() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir_all(assets.join("shaders")).unwrap();
    let raw = AssetSourcePath::new("assets/simple.3d.WGSL").unwrap();
    fs::write(project.join(raw.as_str()), LIGHTING_3D).unwrap();
    write_asset(
        &assets,
        "shaders/tuning.wesl",
        SHARED_MODULE,
        SHADER_LIB_IMPORTER,
        "()",
        GAIN,
    );
    let settings = r#"(features: {"USE_LIBRARY": true}, tier: LeanPbr, vertex_bounds_padding: 0.25, uses_scene_color: true)"#;
    write_asset(
        &assets,
        "effect.3d.wesl",
        SHADER_3D,
        SHADER_3D_IMPORTER,
        settings,
        WESL_3D,
    );
    let importers = default_importers().unwrap();
    let version = importers.get(SHADER_3D_IMPORTER).unwrap().version();
    let (library, bases) = version
        .strip_prefix("nara.material3d.nm3s.v1.abi2.uniformity1.")
        .unwrap()
        .split_once('.')
        .unwrap();
    assert_eq!((library.len(), bases.len()), (64, 64));
    assert_eq!(NpakEntryKind::Shader3d.to_wire(), 22);
    let database = ProjectAssetDatabase::scan_with_importers(
        project,
        &[AssetSourcePath::new("assets").unwrap()],
        AssetScanMode::Discover,
        &importers,
    )
    .unwrap();
    let meta = database.record_for_path(&raw).unwrap().meta().unwrap();
    assert_eq!(meta.importer(), SHADER_3D_IMPORTER);
    let raw_id = meta.id();
    let wesl_id = SHADER_3D.parse().unwrap();
    declare_assets(project, &[SHADER_3D, &raw_id.to_string()]);

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let first = cook();
    assert_eq!((first.cache_hits, first.cache_misses), (0, 2));
    let first_bytes = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(first_bytes.clone()).unwrap();
    assert!(archive.entry(SHARED_MODULE.parse().unwrap()).is_none());
    let decoded = |archive: &NpakArchive, id| {
        let bytes = archive.read_kind(id, NpakEntryKind::Shader3d).unwrap();
        assert_eq!(&bytes[..12], b"NM3S\x01\0\0\0\x02\0\0\0");
        let mut unsupported_abi = bytes.clone();
        unsupported_abi[8] = 1;
        assert!(matches!(
            Shader3dAsset::from_cooked(&unsupported_abi),
            Err(nara_pbr_shader::Shader3dAssetError::HookAbi(1))
        ));
        Shader3dAsset::from_cooked(&bytes).unwrap()
    };
    assert_eq!(
        decoded(&archive, raw_id).compiled().options(),
        Material3dOptions::default()
    );
    let shader = decoded(&archive, wesl_id);
    let compiled = shader.compiled();
    assert_eq!(
        compiled.options(),
        Material3dOptions {
            tier: MaterialLayoutTier::LeanPbr,
            vertex_bounds_padding: 0.25,
            uses_scene_color: true,
        }
    );
    assert!(compiled.hooks().lighting_custom);
    let parameters = compiled.parameter_layout().unwrap();
    assert_eq!(parameters.fields()[0].name(), "strength");
    assert_eq!(parameters.fields()[0].offset(), 0);
    assert!(!compiled.source().contains("import "));
    assert!(compiled.source().contains("return 0.25;"));
    let warm = cook();
    assert_eq!((warm.cache_hits, warm.cache_misses), (2, 0));
    assert_eq!(fs::read(&warm.archive).unwrap(), first_bytes);
    let first_digest = compiled.digest();
    let helper = assets.join("shaders/tuning.wesl");
    fs::write(&helper, GAIN.replace("0.25", "0.75")).unwrap();
    let edited = cook();
    assert_eq!((edited.cache_hits, edited.cache_misses), (1, 1));
    let archive = NpakArchive::open(&edited.archive).unwrap();
    let shader = decoded(&archive, wesl_id);
    assert_ne!(shader.compiled().digest(), first_digest);
    assert!(shader.compiled().source().contains("return 0.75;"));
    drop(archive);

    let sidecar = assets.join("effect.3d.wesl.meta");
    let sidecar_text = fs::read_to_string(&sidecar).unwrap();
    let mut settings = sidecar_text.clone();
    let mut previous = shader.compiled().digest();
    for (before, after, options, use_library) in [
        (
            "0.25",
            "0.5",
            Material3dOptions {
                tier: MaterialLayoutTier::LeanPbr,
                vertex_bounds_padding: 0.5,
                uses_scene_color: true,
            },
            true,
        ),
        (
            "LeanPbr",
            "UnlitCustom",
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                vertex_bounds_padding: 0.5,
                uses_scene_color: true,
            },
            true,
        ),
        (
            "uses_scene_color: true",
            "uses_scene_color: false",
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                vertex_bounds_padding: 0.5,
                uses_scene_color: false,
            },
            true,
        ),
        (
            "\"USE_LIBRARY\": true",
            "\"USE_LIBRARY\": false",
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                vertex_bounds_padding: 0.5,
                uses_scene_color: false,
            },
            false,
        ),
    ] {
        assert!(settings.contains(before));
        settings = settings.replace(before, after);
        fs::write(&sidecar, &settings).unwrap();
        let settings_edit = cook();
        assert_eq!(
            (settings_edit.cache_hits, settings_edit.cache_misses),
            (1, 1),
            "{after}"
        );
        let archive = NpakArchive::open(&settings_edit.archive).unwrap();
        let shader = decoded(&archive, wesl_id);
        let compiled = shader.compiled();
        assert_eq!(compiled.options(), options);
        assert_eq!(compiled.source().contains("return 0.75;"), use_library);
        assert_ne!(compiled.digest(), previous);
        previous = compiled.digest();
    }

    fs::write(
        &sidecar,
        sidecar_text.replace("uses_scene_color", "use_scene_color"),
    )
    .unwrap();
    let error = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(matches!(error, DeliveryError::Asset { id, message, .. }
        if id == wesl_id && message.contains("use_scene_color")));
}

#[test]
fn cook_rejects_3d_uniformity_errors_and_corrupt_products_before_publication() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    declare_assets(project, &[SHADER_3D]);
    let name = "effect.3d.wesl";
    write_asset(
        &assets,
        name,
        SHADER_3D,
        SHADER_3D_IMPORTER,
        "()",
        LIGHTING_3D,
    );
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let manifest = report.segmented.as_ref().unwrap().manifest.clone();
    let files = [
        report.archive,
        manifest,
        report.pso_manifest.clone().unwrap(),
        report.pso_manifest_cooked.clone().unwrap(),
    ];
    let published = files.each_ref().map(|path| fs::read(path).unwrap());

    let divergent = LIGHTING_3D.replace(
        "return input.shaded_color;",
        "if input.uv0.x > 0.5 { return vec3f(dpdx(input.uv0.x)); }\nreturn input.shaded_color;",
    );
    fs::write(assets.join(name), divergent).unwrap();
    let error = cook().unwrap_err();
    assert!(
        matches!(&error, DeliveryError::Asset { id, message, .. }
        if *id == SHADER_3D.parse().unwrap() && message.contains("dpdx") && message.contains("uniform")),
        "{error}"
    );

    let archive = NpakArchive::from_bytes(published[0].clone()).unwrap();
    let mut invalid = archive
        .read_kind(SHADER_3D.parse().unwrap(), NpakEntryKind::Shader3d)
        .unwrap();
    *invalid.last_mut().unwrap() ^= 1;
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.corrupt_nm3s", "1", move |_, context| {
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Shader3d,
                invalid.clone(),
                Vec::new(),
            ))
        })
        .unwrap();
    write_asset(
        &assets,
        name,
        SHADER_3D,
        "fixture.corrupt_nm3s",
        "()",
        LIGHTING_3D,
    );
    let error = cook_project_with_importers(
        project,
        ProjectTrust::Untrusted,
        importers,
        || false,
        |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(&error, DeliveryError::Asset { id, message, .. }
        if *id == SHADER_3D.parse().unwrap() && message.contains("NM3S BLAKE3 digest mismatch")),
        "{error}"
    );
    assert_eq!(files.map(|path| fs::read(path).unwrap()), published);
}
