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
        .strip_prefix("nara.material3d.nm3s.v1.abi1.uniformity1.")
        .unwrap()
        .split_once('.')
        .unwrap();
    assert_eq!((library.len(), bases.len()), (64, 64));
    assert_eq!(NpakEntryKind::Material3dShader.to_wire(), 22);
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
        let bytes = archive
            .read_kind(id, NpakEntryKind::Material3dShader)
            .unwrap();
        assert_eq!(&bytes[..12], b"NM3S\x01\0\0\0\x01\0\0\0");
        let mut unsupported_abi = bytes.clone();
        unsupported_abi[8] = 2;
        assert!(Material3dShaderAsset::from_cooked(&unsupported_abi).is_err());
        Material3dShaderAsset::from_cooked(&bytes).unwrap()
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
        .read_kind(SHADER_3D.parse().unwrap(), NpakEntryKind::Material3dShader)
        .unwrap();
    *invalid.last_mut().unwrap() ^= 1;
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.corrupt_nm3s", "1", move |_, context| {
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Material3dShader,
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

#[test]
fn cook_synthesizes_canonical_pso_manifests_from_model_draws_and_shader_products() {
    use nara_asset::{
        ImportedProduct,
        model::{
            AlphaMode, Indices, Material3dAsset, Material3dDescriptor, MeshAsset, MeshTopology,
            ModelAsset, ModelNode, ModelPrimitive,
        },
    };
    use nara_core::{Affine3A, Vec3};

    const MODEL: &str = "0193a100-1111-7000-8000-00000000000a";
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    declare_assets(project, &[MODEL]);
    write_asset(
        &assets,
        "example.shape",
        MODEL,
        "fixture.pso_model",
        "()",
        "mesh model",
    );
    write_asset(
        &assets,
        "effect.3d.wgsl",
        SHADER_3D,
        SHADER_3D_IMPORTER,
        "(tier: LeanPbr, uses_scene_color: true)",
        LIGHTING_3D,
    );
    let shader_ref = AssetProductRef::primary(SHADER_3D.parse().unwrap());
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.pso_model", "1", move |_, context| {
            let triangle = context.named_subproduct("triangle")?;
            let line = context.named_subproduct("line")?;
            let mask = context.named_subproduct("mask")?;
            let blend = context.named_subproduct("blend")?;
            let model = ModelAsset::new(vec![ModelNode {
                id: "0193a100-1111-7000-8000-000000000070".parse().unwrap(),
                name: "Draws".into(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                primitives: [
                    (triangle, Some(mask)),
                    (line, Some(blend)),
                    (line, None),
                    (triangle, None),
                ]
                .into_iter()
                .map(|(mesh, material)| ModelPrimitive { mesh, material })
                .collect(),
                skin: None,
                morph_weights: None,
                camera: None,
                light: None,
            }])
            .unwrap();
            let mut products = Vec::new();
            for (reference, topology, indices) in [
                (triangle, MeshTopology::TriangleList, vec![0, 1, 2]),
                (line, MeshTopology::LineList, vec![0, 1]),
            ] {
                let mesh = MeshAsset::from_streams(
                    vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                    Indices::U32(indices),
                    Default::default(),
                    topology,
                    Vec::new(),
                )
                .unwrap();
                products.push(ImportedProduct::new(
                    reference,
                    NpakEntryKind::Mesh,
                    mesh.encode_cooked().unwrap(),
                    Vec::new(),
                ));
            }
            for (reference, alpha_mode, double_sided, dependencies) in [
                (
                    mask,
                    AlphaMode::Mask { cutoff: 0.5 },
                    true,
                    vec![shader_ref],
                ),
                (
                    blend,
                    AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
                    false,
                    Vec::new(),
                ),
            ] {
                let material = Material3dAsset::new(Material3dDescriptor {
                    alpha_mode,
                    double_sided,
                    ..Default::default()
                })
                .unwrap();
                products.push(ImportedProduct::new(
                    reference,
                    NpakEntryKind::Material3d,
                    material.encode_cooked().unwrap(),
                    dependencies,
                ));
            }
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(context.source_id()),
                    NpakEntryKind::Model,
                    model.encode_cooked().unwrap(),
                    vec![triangle, line, mask, blend],
                ),
                products,
            )
            .map_err(nara_asset::ImportError::adapter)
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
        .unwrap()
    };
    let report = cook();
    let assets_manifest = &report.segmented.as_ref().unwrap().manifest;
    assert_eq!(
        report.pso_manifest.clone().unwrap(),
        assets_manifest.with_file_name(PSO_MANIFEST)
    );
    assert_eq!(
        report.pso_manifest_cooked.clone().unwrap(),
        assets_manifest.with_file_name(PSO_MANIFEST_COOKED)
    );
    let archive = NpakArchive::open(&report.archive).unwrap();
    let shader_bytes = archive
        .read_product_kind(shader_ref, NpakEntryKind::Material3dShader)
        .unwrap();
    let shader = Material3dShaderAsset::from_cooked(&shader_bytes).unwrap();
    drop(archive);

    let json = fs::read(report.pso_manifest.as_ref().unwrap()).unwrap();
    let binary = fs::read(report.pso_manifest_cooked.as_ref().unwrap()).unwrap();
    let manifest = crate::delivery::assets::pso::decode_pso_manifest_json(&json).unwrap();
    assert_eq!(PsoManifest::from_cooked(&binary).unwrap(), manifest);
    let text = std::str::from_utf8(&json).unwrap();
    assert!(text.starts_with(r#"{"schema":"nara.pso-manifest.v1","version":1,"entries":["#));
    for (expected, invalid) in [
        ("nara.pso-manifest.v1", "other.pso-manifest.v1"),
        (r#""schema":"nara.pso-manifest.v1","#, ""),
        (r#""version":1"#, r#""version":2"#),
        (r#""version":1"#, r#""version":1,"unknown":true"#),
        (r#""custom_shader":null,"#, ""),
    ] {
        assert!(text.contains(expected), "{text}");
        let replaced = text.replacen(expected, invalid, 1);
        assert!(
            crate::delivery::assets::pso::decode_pso_manifest_json(replaced.as_bytes()).is_err(),
            "{replaced}"
        );
    }
    assert!(
        crate::delivery::assets::pso::decode_pso_manifest_json(br#"["nara.pso-manifest.v1",1,[]]"#)
            .is_err()
    );
    let color = PsoPassMask::MESH | PsoPassMask::OUTLINE | PsoPassMask::WIREFRAME;
    let stock = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: Some(stock_shader_digest(MaterialLayoutTier::FullPbr)),
        passes: color | PsoPassMask::DEPTH | PsoPassMask::SHADOW,
    };
    assert_eq!(
        manifest.entries(),
        &[
            stock,
            PsoManifestEntry {
                topology: MeshTopology::LineList,
                passes: color | PsoPassMask::DEPTH,
                ..stock
            },
            PsoManifestEntry {
                alpha: PsoAlphaMode::Mask,
                double_sided: true,
                ..stock
            },
            PsoManifestEntry {
                alpha: PsoAlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
                topology: MeshTopology::LineList,
                passes: color,
                ..stock
            },
            PsoManifestEntry {
                tier: MaterialLayoutTier::LeanPbr,
                alpha: PsoAlphaMode::Mask,
                topology: MeshTopology::TriangleList,
                double_sided: true,
                uses_scene_color: true,
                custom_shader: Some(shader_ref),
                shader_digest: Some(shader.compiled().digest()),
                passes: color | PsoPassMask::SHADOW,
            },
        ]
    );
    let warm = cook();
    assert_eq!((warm.cache_hits, warm.cache_misses), (2, 0));
    assert_eq!(fs::read(warm.pso_manifest.as_ref().unwrap()).unwrap(), json);
    assert_eq!(
        fs::read(warm.pso_manifest_cooked.as_ref().unwrap()).unwrap(),
        binary
    );
}
