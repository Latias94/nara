use super::*;

fn loot_contract() -> ProductContract {
    ProductContract {
        stable_kind: "sample.loot.table".into(),
        tag: *b"LOOT",
        version: 1,
        supported_targets: vec![ProductContractTarget::Host],
        validate_payload: std::sync::Arc::new(|bytes| {
            if bytes == b"loot-v1" {
                Ok(())
            } else {
                Err("invalid loot header".into())
            }
        }),
    }
}

#[test]
fn contracts_reject_collisions_and_distinguish_metadata_from_validated_bytes() {
    let mut registry = ProductContractRegistry::default();
    let contract = loot_contract();
    let kind = contract.entry_kind();
    let product = AssetProductRef::primary(ENTRY.parse().unwrap());
    let validate = |registry: &ProductContractRegistry, kind, bytes: Option<&[u8]>| {
        registry.validate_product(
            "assets/reward.loot",
            product,
            kind,
            bytes,
            ExportTarget::Host,
        )
    };
    assert!(matches!(
        validate(&registry, kind, None),
        Err(ProductContractError::Unregistered { .. })
    ));
    registry.register(contract.clone()).unwrap();
    assert!(matches!(
        registry.register(ProductContract {
            stable_kind: "other.kind".into(),
            ..contract.clone()
        }),
        Err(ProductContractError::DuplicateTag(_))
    ));
    assert!(matches!(
        registry.register(ProductContract {
            tag: *b"NEXT",
            ..contract.clone()
        }),
        Err(ProductContractError::DuplicateStableKind(_))
    ));
    for kind in [kind, NpakEntryKind::custom(&contract.stable_kind).unwrap()] {
        assert_eq!(
            validate(&registry, kind, None).unwrap(),
            ProductValidationOutcome::MetadataOnlyUnverified
        );
        assert_eq!(
            validate(&registry, kind, Some(b"loot-v1")).unwrap(),
            ProductValidationOutcome::FullContractVerified
        );
        assert!(matches!(
            validate(&registry, kind, Some(b"")),
            Err(ProductContractError::InvalidPayload { .. })
        ));
    }
}

#[cfg(feature = "web-export")]
#[test]
fn web_reader_diagnostic_identifies_the_source_product_and_contract() {
    let mut registry = ProductContractRegistry::default();
    let contract = loot_contract();
    let kind = contract.entry_kind();
    registry.register(contract).unwrap();
    let product = AssetProductRef::primary(ENTRY.parse().unwrap());
    let message = registry
        .validate_product("assets/reward.loot", product, kind, None, ExportTarget::Web)
        .unwrap_err()
        .to_string();
    for part in [
        "assets/reward.loot",
        ENTRY,
        "sample.loot.table",
        "LOOT",
        "Web lacks reader",
        "Host",
    ] {
        assert!(message.contains(part), "{message}");
    }
}

#[test]
fn cached_custom_products_run_the_current_validator_before_publication() {
    use nara_asset::ImportedBundle;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fs::write(
        project.join("nara.toml"),
        format!("[project]\nname='Loot'\nversion='0.1.0'\n[delivery]\nassets=['{ENTRY}']\n"),
    )
    .unwrap();
    let root = project.join("assets");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("reward.loot"), b"corrupt").unwrap();
    fs::write(
        root.join("reward.loot.meta"),
        format!(r#"AssetMeta(id: "{ENTRY}", importer: "sample.loot", settings: ())"#),
    )
    .unwrap();
    let kind = loot_contract().entry_kind();
    let imports = Arc::new(AtomicUsize::new(0));
    let calls = imports.clone();
    let mut importers = default_importers().unwrap();
    importers
        .register_limited_adapter("sample.loot", "1", 1024, move |bytes, ctx| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                kind,
                bytes.to_vec(),
                vec![],
            ))
        })
        .unwrap();
    let cook = |importers: DeliveryImporters| {
        cook_project_with_importers(
            project,
            ProjectTrust::Untrusted,
            importers,
            || false,
            |_| {},
        )
    };
    assert_eq!(cook(importers.clone().into()).unwrap().cache_misses, 1);
    let mut registry = ProductContractRegistry::default();
    registry.register(loot_contract()).unwrap();
    let strict = || cook(registry.clone().with_importers(importers.clone()));
    let error = strict().unwrap_err().to_string();
    assert!(error.contains("invalid loot header"), "{error}");
    assert_eq!(imports.load(Ordering::Relaxed), 1);
    fs::write(root.join("reward.loot"), b"loot-v1").unwrap();
    assert_eq!(strict().unwrap().cache_misses, 1);
    assert_eq!(strict().unwrap().cache_hits, 1);
    assert_eq!(imports.load(Ordering::Relaxed), 2);
}

#[test]
fn cook_supplies_uuid_source_to_uncached_path_independent_importers() {
    use nara_asset::{AssetImporter, ImportContext, ImportError, ImportedBundle};

    struct UncachedImporter {
        dependency: AssetId,
        replaced_sidecar: Option<PathBuf>,
    }

    impl AssetImporter for UncachedImporter {
        fn id(&self) -> &str {
            "fixture.uncached"
        }

        fn version(&self) -> &str {
            "1"
        }

        fn caches_outputs(&self) -> bool {
            false
        }

        fn uses_source_path(&self) -> bool {
            self.replaced_sidecar.is_some()
        }

        fn import(
            &self,
            bytes: &[u8],
            ctx: &ImportContext<'_>,
        ) -> Result<ImportedBundle, ImportError> {
            if let Some(path) = &self.replaced_sidecar {
                fs::write(
                    path,
                    format!(
                        r#"AssetMeta(id: "{}", importer: "nara.raw", settings: ())"#,
                        ctx.source_id(),
                    ),
                )
                .map_err(ImportError::adapter)?;
            }
            let mut payload = bytes.to_vec();
            payload.extend_from_slice(&ctx.read_source(self.dependency)?);
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                payload,
                vec![AssetProductRef::primary(self.dependency)],
            ))
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    let asset: AssetId = "0193a100-1111-7000-8000-000000000081".parse().unwrap();
    let dependency: AssetId = "0193a100-1111-7000-8000-000000000082".parse().unwrap();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{asset}']\n"
        ),
    )
    .unwrap();
    let root = project.join("assets");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("entry.txt"), b"entry:").unwrap();
    for (name, id, importer) in [
        ("entry.txt", asset, "fixture.uncached"),
        ("dependency.txt", dependency, "nara.raw"),
    ] {
        fs::write(
            root.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let importers = |replaced_sidecar| {
        let mut importers = default_importers().unwrap();
        importers
            .register(UncachedImporter {
                dependency,
                replaced_sidecar,
            })
            .unwrap();
        importers
    };
    let path_independent = importers(None);

    for bytes in [b"first", b"later"] {
        fs::write(root.join("dependency.txt"), bytes).unwrap();
        let report = cook_project_with_importers(
            project,
            ProjectTrust::Untrusted,
            path_independent.clone(),
            || false,
            |_| {},
        )
        .unwrap();
        let archive = NpakArchive::from_bytes(fs::read(report.archive).unwrap()).unwrap();
        assert_eq!(
            archive.read(asset).unwrap(),
            [b"entry:", bytes.as_slice()].concat()
        );
        assert_eq!(archive.read(dependency).unwrap(), bytes);
    }

    let error = cook_project_with_importers(
        project,
        ProjectTrust::Untrusted,
        importers(Some(root.join("dependency.txt.meta"))),
        || false,
        |_| {},
    )
    .unwrap_err();
    assert!(matches!(
        error,
        DeliveryError::Asset { id, message, .. }
            if id == asset && message.contains("sidecar identity changed since discovery"),
    ));
}

#[test]
fn cook_preserves_custom_kinds_and_compression_across_cache_hits() {
    use nara_asset::{
        ImportedBundle, ImportedProduct, ProductCompression, cooked::MAX_NPAK_LZ4_BYTES,
    };

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    let manifest = project.join("nara.toml");
    let project_header = "[project]\nname = 'Dialogue fixture'\nversion = '0.1.0'\n[delivery]\n";
    fs::write(&manifest, format!("{project_header}assets = ['{ENTRY}']\n")).unwrap();
    let root = project.join("assets");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("sample.dialogue"), b"a scene of dialogue").unwrap();
    fs::write(
        root.join("sample.dialogue.meta"),
        format!(r#"AssetMeta(id: "{ENTRY}", importer: "vendor.dialogue", settings: ())"#),
    )
    .unwrap();

    let kind = NpakEntryKind::custom("vendor.dialogue.v1").unwrap();
    let mut importers = default_importers().unwrap();
    importers
        .register_limited_adapter("vendor.dialogue", "v1", 1024, move |_, ctx| {
            let primary = AssetProductRef::primary(ctx.source_id());
            ImportedBundle::new(
                ImportedProduct::new(primary, kind, vec![7; 512], vec![]),
                vec![
                    ImportedProduct::new(
                        ctx.named_subproduct("large")?,
                        kind,
                        vec![11; MAX_NPAK_LZ4_BYTES + 1],
                        vec![],
                    ),
                    ImportedProduct::new(
                        ctx.named_subproduct("raw")?,
                        kind,
                        vec![13; 2048],
                        vec![],
                    )
                    .with_compression(ProductCompression::None),
                    ImportedProduct::new(
                        ctx.named_subproduct("zstd")?,
                        kind,
                        vec![17; 2048],
                        vec![],
                    )
                    .with_compression(ProductCompression::Zstd),
                ],
            )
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
    let first = cook().unwrap();
    let first_contents = fs::read(&first.archive).unwrap();
    let second = cook().unwrap();
    assert_eq!((first.cache_misses, second.cache_hits), (1, 1));
    let contents = fs::read(&second.archive).unwrap();
    assert_eq!(contents, first_contents);
    let archive = NpakArchive::from_bytes(contents.clone()).unwrap();
    let asset = ENTRY.parse().unwrap();
    let meta = nara_asset::AssetMeta::from_ron(
        fs::read_to_string(root.join("sample.dialogue.meta")).unwrap(),
    )
    .unwrap();
    let ctx = nara_asset::ImportContext::new(&meta, "test");
    let primary = AssetProductRef::primary(asset);
    for (reference, compression, byte, len) in [
        (primary, NpakCompression::Lz4, 7, 512),
        (
            ctx.named_subproduct("large").unwrap(),
            NpakCompression::Zstd,
            11,
            MAX_NPAK_LZ4_BYTES + 1,
        ),
        (
            ctx.named_subproduct("raw").unwrap(),
            NpakCompression::None,
            13,
            2048,
        ),
        (
            ctx.named_subproduct("zstd").unwrap(),
            NpakCompression::Zstd,
            17,
            2048,
        ),
    ] {
        assert_eq!(
            archive.entry_product(reference).unwrap().compression,
            compression
        );
        assert_eq!(
            archive.read_product_kind(reference, kind).unwrap(),
            vec![byte; len]
        );
    }
    assert!(matches!(
        archive.read_product_kind(primary, NpakEntryKind::Raw),
        Err(nara_asset::cooked::NpakError::WrongKind { actual, .. }) if actual == kind
    ));
    fs::write(manifest, format!("{project_header}scenes = ['{ENTRY}']\n")).unwrap();
    assert!(matches!(
        cook(),
        Err(DeliveryError::WrongProductKind { reference, expected: NpakEntryKind::Scene, actual, .. })
            if reference == primary && actual == kind
    ));
    assert_eq!(fs::read(second.archive).unwrap(), contents);
}

#[test]
fn custom_importer_cooks_all_products_and_follows_exact_dependencies() {
    use nara_asset::{
        AssetRef, ImportedBundle, ImportedProduct,
        model::{MeshAsset, ModelAsset, ModelNode, ModelPrimitive},
    };
    use nara_core::{Affine3A, Vec3};
    use nara_reflect::{
        AssetReferenceDemand, ComponentFieldId, ComponentFieldPath, ComponentFieldSchema,
        ComponentValueShape, encode_asset_reference_value,
    };

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fixture(project);
    let root = project.join("assets");
    let model_id: AssetId = "0193a100-1111-7000-8000-000000000086".parse().unwrap();
    fs::write(root.join("example.shape"), b"triangle").unwrap();
    let raw_meta =
        format!(r#"AssetMeta(id: "{model_id}", importer: "fixture.shape", settings: ())"#);
    fs::write(root.join("example.shape.meta"), &raw_meta).unwrap();
    let meta = nara_asset::AssetMeta::from_ron(&raw_meta).unwrap();
    let mesh_ref = nara_asset::ImportContext::new(&meta, "test")
        .named_subproduct("mesh")
        .unwrap();
    let component = ComponentTypeId::new("fixture.MeshReference");
    let version = ComponentSchemaVersion::ONE;
    let schema = ComponentSchema::new(component.clone(), "Mesh reference", version)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_postcard_codec()
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("mesh"),
            "mesh",
            ComponentFieldPath::from_fields(["mesh"]),
            ComponentValueShape::asset_ref(AssetReferenceDemand::Immediate),
        )
        .with_capabilities([ComponentCapability::Scene, ComponentCapability::AssetRef])]);
    let schemas = ComponentSchemaCatalog::from_components([schema]).unwrap();
    finish_refresh(
        project,
        ExitStatus::from_raw(0),
        schemas.to_json_string().unwrap().as_bytes(),
        || false,
    )
    .unwrap();
    let scene_path = root.join("entry.scene.ron");
    let mut scene = SceneDocument::read(&scene_path).unwrap();
    scene.entities[0].components.insert(
        component,
        SceneComponent::known(
            version,
            ComponentValue::map([(
                "mesh",
                encode_asset_reference_value(&AssetRef::product(mesh_ref)).unwrap(),
            )]),
        ),
    );
    scene.write_with(&scene_path, schemas.components()).unwrap();

    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.shape", "1", |bytes, context| {
            assert_eq!(bytes, b"triangle");
            let mesh_ref = context.named_subproduct("mesh")?;
            let mesh = MeshAsset::new(
                vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                vec![0, 1, 2],
                Default::default(),
            )
            .unwrap();
            let model = ModelAsset::new(vec![ModelNode {
                id: "0193a100-1111-7000-8000-000000000071".parse().unwrap(),
                name: "Triangle".into(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                primitives: vec![ModelPrimitive {
                    mesh: mesh_ref,
                    material: None,
                }],
                skin: None,
                morph_weights: None,
                camera: None,
                light: None,
            }])
            .unwrap();
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(context.source_id()),
                    NpakEntryKind::Model,
                    model.encode_cooked().unwrap(),
                    vec![mesh_ref],
                ),
                vec![ImportedProduct::new(
                    mesh_ref,
                    NpakEntryKind::Mesh,
                    mesh.encode_cooked().unwrap(),
                    vec![AssetProductRef::primary(UNUSED.parse().unwrap())],
                )],
            )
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
    let cold = cook().unwrap();
    let bytes = fs::read(&cold.archive).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    let model =
        ModelAsset::from_cooked(&archive.read_kind(model_id, NpakEntryKind::Model).unwrap())
            .unwrap();
    assert_eq!(model.nodes()[0].primitives[0].mesh, mesh_ref);
    let mesh = MeshAsset::from_cooked(
        &archive
            .read_product_kind(mesh_ref, NpakEntryKind::Mesh)
            .unwrap(),
    )
    .unwrap();
    assert!(mesh.indices().iter().eq([0, 1, 2]));
    assert_eq!(archive.read(UNUSED.parse().unwrap()).unwrap(), b"unused");
    let scene = archive
        .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::Scene)
        .unwrap();
    assert!(
        CookedScene::parse(&scene)
            .unwrap()
            .asset_dependencies()
            .contains(&mesh_ref)
    );
    let warm = cook().unwrap();
    assert_eq!(
        (
            cold.assets,
            cold.cache_misses,
            warm.cache_hits,
            warm.cache_misses
        ),
        (7, 6, 6, 0)
    );
    assert_eq!(fs::read(&warm.archive).unwrap(), bytes);
}

#[test]
fn cook_validates_custom_product_payloads_and_deformation_links_before_publication() {
    use nara_asset::{
        ImportedBundle, ImportedProduct,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
        model::{
            MeshAsset, MeshAttributes, ModelAsset, ModelNode, ModelPrimitive, ModelSkin,
            SkeletonAsset, SkeletonJoint, VertexSkin,
        },
    };
    use nara_core::{Affine3A, Vec3};

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fixture(project);
    let id: AssetId = "0193a100-1111-7000-8000-000000000086".parse().unwrap();
    let manifest_path = project.join("nara.toml");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    fs::write(manifest_path, format!("{manifest}assets = ['{id}']\n")).unwrap();
    let source = project.join("assets/custom.model");
    fs::write(
        source.with_extension("model.meta"),
        format!(r#"AssetMeta(id: "{id}", importer: "fixture.model", settings: ())"#),
    )
    .unwrap();
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.model", "1", |bytes, ctx| {
            let mesh = ctx.named_subproduct("mesh")?;
            let skeleton = ctx.named_subproduct("skeleton")?;
            let image = ctx.named_subproduct("image")?;
            let scale_x = match bytes {
                b"mirrored" => -1.0,
                b"zero scale" => 0.0,
                _ => 1.0,
            };
            let model = ModelAsset::new(vec![ModelNode {
                id: "0193a100-1111-7000-8000-000000000072".parse().unwrap(),
                name: "Root".into(),
                parent: None,
                local_transform: Affine3A::from_scale(Vec3::new(scale_x, 1.0, 1.0)),
                primitives: vec![ModelPrimitive {
                    mesh,
                    material: None,
                }],
                skin: Some(ModelSkin {
                    skeleton,
                    joints: vec![0],
                }),
                morph_weights: (bytes == b"bad morph").then(|| vec![0.5]),
                camera: None,
                light: None,
            }])
            .unwrap();
            let joint = u16::from(bytes == b"bad skin");
            let skinned = MeshAsset::new(
                vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                vec![0, 1, 2],
                MeshAttributes {
                    skin: Some(vec![
                        VertexSkin {
                            joints: [joint; 4],
                            weights: [1.0, 0.0, 0.0, 0.0]
                        };
                        3
                    ]),
                    ..Default::default()
                },
            )
            .unwrap();
            let rig = SkeletonAsset::new(vec![SkeletonJoint {
                name: "Root".into(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                inverse_bind: Affine3A::IDENTITY,
            }])
            .unwrap();
            let image_bytes = if bytes == b"bad image" {
                b"not NIMG".to_vec()
            } else {
                ImageAsset::new(
                    ImageExtent::new(1, 1),
                    ImageFormat::Rgba8,
                    ImageColorSpace::Linear,
                    vec![255; 4],
                )
                .unwrap()
                .encode_cooked()
                .unwrap()
            };
            let mut model_bytes = model.encode_cooked().unwrap();
            if bytes == b"sheared transform" {
                const FIRST_TRANSFORM: usize = 10 + 16 + 4;
                model_bytes[FIRST_TRANSFORM + 3 * 4..][..4].copy_from_slice(&1.0f32.to_le_bytes());
            }
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(ctx.source_id()),
                    NpakEntryKind::Model,
                    model_bytes,
                    Vec::new(),
                ),
                vec![
                    ImportedProduct::new(
                        mesh,
                        NpakEntryKind::Mesh,
                        skinned.encode_cooked().unwrap(),
                        Vec::new(),
                    ),
                    ImportedProduct::new(
                        skeleton,
                        NpakEntryKind::Skeleton,
                        rig.encode_cooked().unwrap(),
                        Vec::new(),
                    ),
                    ImportedProduct::new(image, NpakEntryKind::Image, image_bytes, Vec::new()),
                ],
            )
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
    for (input, scale_x) in [("mirrored", -1.0), ("zero scale", 0.0)] {
        fs::write(&source, input).unwrap();
        let archive = NpakArchive::from_bytes(fs::read(cook().unwrap().archive).unwrap()).unwrap();
        let model =
            ModelAsset::from_cooked(&archive.read_kind(id, NpakEntryKind::Model).unwrap()).unwrap();
        assert_eq!(
            model.nodes()[0].local_transform,
            Affine3A::from_scale(Vec3::new(scale_x, 1.0, 1.0)),
        );
    }
    let report = cook().unwrap();
    let published = fs::read(&report.archive).unwrap();
    for (input, diagnosis) in [
        ("sheared transform", "shear-free TRS"),
        ("bad skin", "joint"),
        ("bad image", "cooked image"),
        ("bad morph", "morph weights"),
    ] {
        fs::write(&source, input).unwrap();
        let error = cook().unwrap_err();
        assert!(
            matches!(error.root_error(), DeliveryError::Asset { id: failed, message, .. }
            if *failed == id && message.contains(diagnosis)),
            "{error}"
        );
        assert_eq!(fs::read(&report.archive).unwrap(), published);
    }
}
