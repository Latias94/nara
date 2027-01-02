use super::*;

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
        .read_product_kind(shader_ref, NpakEntryKind::Shader3d)
        .unwrap();
    let shader = Shader3dAsset::from_cooked(&shader_bytes).unwrap();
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
