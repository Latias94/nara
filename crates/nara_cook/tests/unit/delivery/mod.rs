use std::{
    process::ExitStatus,
    time::{Duration, UNIX_EPOCH},
};

use nara_asset::cooked::{NpakArchive, NpakCompression, NpakEntryKind};
use nara_audio::AudioClipSource;
use nara_reflect::{
    ComponentCapability, ComponentSchema, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    Schema,
};
use nara_scene::{
    authoring::{SceneComponent, SceneDocument},
    cooked::CookedScene,
};

use crate::schema::{SCHEMA_CACHE_PATH, finish_refresh};

use super::*;

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt as _;
#[cfg(windows)]
use std::os::windows::process::ExitStatusExt as _;

const ENTRY: &str = "0193a100-1111-7000-8000-000000000001";
const PREFAB: &str = "0193a100-1111-7000-8000-000000000002";
const PNG: &str = "0193a100-1111-7000-8000-000000000003";
const MATERIAL: &str = "0193a100-1111-7000-8000-000000000004";
const SHADER: &str = "0193a100-1111-7000-8000-000000000005";
const UNUSED: &str = "0193a100-1111-7000-8000-000000000006";

const VALID_SHADER: &str = "fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> { return sampled * tint * material_parameters.color; }";

mod fret;
mod image_links;
mod nav;
mod roots;
mod targets;
mod wesl;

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
        (asset::FONT_IMPORTER, asset::FONT_EXTENSIONS),
        (asset::HEIGHTFIELD_IMPORTER, asset::HEIGHTFIELD_EXTENSIONS),
        (asset::LOCALIZATION_IMPORTER, asset::LOCALIZATION_EXTENSIONS),
        (asset::MATERIAL_IMPORTER, asset::MATERIAL_EXTENSIONS),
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
        (asset::NAV_MESH_IMPORTER, asset::NAV_MESH_EXTENSIONS),
        (asset::SHADER_IMPORTER, asset::SHADER_EXTENSIONS),
        (asset::WESL_SHADER_IMPORTER, asset::WESL_SHADER_EXTENSIONS),
        (
            asset::POST_PROCESS_SHADER_IMPORTER,
            asset::POST_PROCESS_SHADER_EXTENSIONS,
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
        &["png"]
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
fn cook_packs_animation_graph_clip_dependencies_and_enforces_their_kind() {
    use nara_animation::graph::CookedAnimationGraph;

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    let assets = project.join("assets");
    let graph: AssetId = ENTRY.parse().unwrap();
    let clip: AssetId = UNUSED.parse().unwrap();
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{graph}']\n",
        ),
    )
    .unwrap();
    let write = |file: &str, importer: &str, id, source: &str| {
        fs::write(assets.join(file), source).unwrap();
        fs::write(
            assets.join(format!("{file}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#,),
        )
        .unwrap();
    };
    write(
        "run.animgraph.ron",
        "nara.animation-graph",
        graph,
        &format!(r#"AnimationGraph(root: Clip((clip: Asset("{clip}"))))"#,),
    );
    write(
        "run.anim.ron",
        "nara.property-animation",
        clip,
        "PropertyAnimationClip(duration_ns: 20, tracks: [])",
    );
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let archive = NpakArchive::open(cook().unwrap().archive).unwrap();
    let bytes = archive
        .read_kind(graph, NpakEntryKind::AnimationGraph)
        .unwrap();
    assert_eq!(NpakEntryKind::AnimationGraph.to_wire(), 21);
    assert_eq!(
        CookedAnimationGraph::from_cooked(&bytes)
            .unwrap()
            .clip_dependencies(),
        &[AssetProductRef::primary(clip)]
    );
    assert!(
        archive
            .read_kind(clip, NpakEntryKind::PropertyAnimation)
            .is_ok()
    );

    fs::remove_file(assets.join("run.anim.ron")).unwrap();
    fs::remove_file(assets.join("run.anim.ron.meta")).unwrap();
    write("run.bin", "nara.raw", clip, "not a clip");
    assert!(matches!(cook(), Err(DeliveryError::WrongProductKind {
        owner, reference, expected: NpakEntryKind::PropertyAnimation, actual: NpakEntryKind::Raw,
    }) if owner == AssetProductRef::primary(graph) && reference == AssetProductRef::primary(clip)));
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
            matches!(&error, DeliveryError::Asset { id: failed, message, .. }
            if *failed == id && message.contains(diagnosis)),
            "{error}"
        );
        assert_eq!(fs::read(&report.archive).unwrap(), published);
    }
}

#[test]
fn cook_validates_and_caches_referenced_audio_and_font() {
    use nara_reflect::{
        AssetReferenceDemand, ComponentFieldId, ComponentFieldPath, ComponentFieldSchema,
        ComponentValueShape,
    };

    const WAV: &[u8] = include_bytes!("../../../../../examples/assets/pickup.wav");
    const FONT: &[u8] = include_bytes!("../../../../nara_ui/assets/FiraSans-Regular.ttf");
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
            _ => assert!(matches!(error, DeliveryError::Asset { id, path, .. }
                if id == clip && path == "assets/pickup.wav")),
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
        assert!(matches!(cook(), Err(DeliveryError::Asset { id: failed, .. }) if failed == id));
        assert_eq!(fs::read(&repeat.archive).unwrap(), bytes);
        fs::write(project.join(path), original).unwrap();
    }
}

#[test]
fn cook_includes_additional_asset_roots_and_caches_them() {
    const FONT: &[u8] = include_bytes!("../../../../nara_ui/assets/FiraSans-Regular.ttf");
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
fn animation_assets_follow_scene_dependencies_and_revalidate_warm_cooks() {
    use nara_scene::{
        authoring::SceneEntity,
        components::{AnimationSource, SpriteAnimatorSource},
    };

    let folder = tempfile::tempdir().unwrap();
    let project = folder.path();
    fixture(project);
    let catalog = ComponentSchemaCatalog::from_components(
        nara_scene::authoring::builtin_component_schemas().unwrap(),
    )
    .unwrap();
    finish_refresh(
        project,
        ExitStatus::from_raw(0),
        catalog.to_json_string().unwrap().as_bytes(),
        || false,
    )
    .unwrap();
    let root = project.join("assets");
    let frames: AssetId = "0193a100-1111-7000-8000-000000000023".parse().unwrap();
    let tracks: AssetId = "0193a100-1111-7000-8000-000000000024".parse().unwrap();
    for (name, id, importer, source) in [
        (
            "actor.flipbook.ron",
            frames,
            "nara.sprite-animation",
            r#"(clips: [(name: "idle", mode: once, frames: [(min: (0.0, 0.0), size: (1.0, 1.0), duration_nanos: 100000000)])])"#,
        ),
        (
            "actor.anim.ron",
            tracks,
            "nara.property-animation",
            r#"(duration_ns: 100000000, tracks: [(component: "nara.Transform2d", path: "rotation", keyframes: [(time_ns: 0, value: F32(0.0)), (time_ns: 100000000, value: F32(1.0))])])"#,
        ),
    ] {
        fs::write(root.join(name), source).unwrap();
        fs::write(
            root.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let actor = ENTRY.parse().unwrap();
    let mut row = SceneEntity::new(actor, "Animated actor");
    row.set(&SpriteAnimatorSource {
        set: frames,
        clip: "idle".into(),
    })
    .unwrap();
    row.set(&AnimationSource { clip: tracks }).unwrap();
    let mut scene = SceneDocument::new(ENTRY.parse().unwrap());
    scene.entities.push(row);
    let scene_path = root.join("entry.scene.ron");
    scene.write(&scene_path).unwrap();

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let first = cook().unwrap();
    assert_eq!((first.assets, first.cache_misses), (3, 3));
    let bytes = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    assert_eq!(
        &archive
            .read_kind(frames, NpakEntryKind::SpriteAnimation)
            .unwrap()[..4],
        b"NSAN"
    );
    assert_eq!(
        &archive
            .read_kind(tracks, NpakEntryKind::PropertyAnimation)
            .unwrap()[..4],
        b"NPAN"
    );
    let second = cook().unwrap();
    assert_eq!((second.cache_hits, second.cache_misses), (3, 0));
    assert_eq!(fs::read(&second.archive).unwrap(), bytes);

    let assert_rejected = |diagnostic: &str| {
        let Err(DeliveryError::Asset { id, message, .. }) = cook() else {
            panic!("expected a scene asset diagnostic for {diagnostic}");
        };
        assert_eq!(id, ENTRY.parse().unwrap());
        assert!(message.contains(&actor.to_string()), "{message}");
        assert!(message.contains(&frames.to_string()), "{message}");
        assert!(message.contains(diagnostic), "{message}");
        assert_eq!(fs::read(&second.archive).unwrap(), bytes);
    };
    scene.entities[0]
        .set(&SpriteAnimatorSource {
            set: frames,
            clip: String::new(),
        })
        .unwrap();
    scene.write(&scene_path).unwrap();
    assert_rejected(r#"empty clip ("")"#);

    // Restore the cached scene and change only the referenced animation set.
    scene.entities[0]
        .set(&SpriteAnimatorSource {
            set: frames,
            clip: "idle".into(),
        })
        .unwrap();
    scene.write(&scene_path).unwrap();
    let frames_path = root.join("actor.flipbook.ron");
    let frames_source = fs::read_to_string(&frames_path).unwrap();
    fs::write(&frames_path, frames_source.replace("\"idle\"", "\"run\"")).unwrap();
    assert_rejected(r#"unknown clip "idle""#);
}

#[test]
fn tilemap_cook_links_and_caches_the_atlas_and_rejects_missing_tiles() {
    use nara_asset::tilemap::TileSetAsset;
    use nara_core::Vec2;
    use nara_scene::authoring::{SceneEntity, TilemapSource};

    let folder = tempfile::tempdir().unwrap();
    let project = folder.path();
    fixture(project);
    let catalog = ComponentSchemaCatalog::from_components(
        nara_scene::authoring::builtin_component_schemas().unwrap(),
    )
    .unwrap();
    finish_refresh(
        project,
        ExitStatus::from_raw(0),
        catalog.to_json_string().unwrap().as_bytes(),
        || false,
    )
    .unwrap();
    let root = project.join("assets");
    let scene_path = root.join("entry.scene.ron");
    let id = "0193a100-1111-7000-8000-000000000022";
    let mut source = TilemapSource {
        tileset: id.parse().unwrap(),
        tile_size: Vec2::splat(2.0),
        width: 2,
        height: 1,
        origin_x: -1,
        origin_y: 0,
        layer: -2,
        cells: vec![0, 1].into(),
    };
    let mut document = SceneDocument::new(ENTRY.parse().unwrap());
    let mut map = SceneEntity::new(ENTRY.parse().unwrap(), "Tiles");
    map.set(&source).unwrap();
    document.entities.push(map);
    document.write(&scene_path).unwrap();
    fs::write(root.join("walls.tileset.ron"), format!(r#"TileSet(image: "{PNG}", layout: (tile_size: (1.0, 1.0), columns: 1, rows: 1), tiles: [(solid: true)])"#)).unwrap();
    fs::write(
        root.join("walls.tileset.ron.meta"),
        format!(r#"AssetMeta(id: "{id}", importer: "nara.tileset", settings: ())"#),
    )
    .unwrap();

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let first = cook().unwrap();
    assert_eq!((first.assets, first.cache_misses), (3, 3));
    let bytes = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    let tileset = archive
        .read_kind(source.tileset, NpakEntryKind::TileSet)
        .unwrap();
    assert_eq!(&tileset[..4], b"NTLS");
    assert_eq!(
        TileSetAsset::from_cooked(&tileset).unwrap().image,
        PNG.parse().unwrap()
    );
    assert!(
        archive
            .read_kind(PNG.parse().unwrap(), NpakEntryKind::Image)
            .is_ok()
    );
    let repeat = cook().unwrap();
    assert_eq!((repeat.cache_hits, repeat.cache_misses), (3, 0));
    assert_eq!(fs::read(&repeat.archive).unwrap(), bytes);

    source.cells.0[1] = 2;
    document.entities[0].set(&source).unwrap();
    document.write(&scene_path).unwrap();
    assert!(
        matches!(cook(), Err(DeliveryError::Asset { message, .. }) if message.contains("selects tile 2"))
    );
    assert_eq!(fs::read(&repeat.archive).unwrap(), bytes);
}

#[test]
fn cook_and_inspect_resolve_render_layers_in_scenes_and_nested_prefabs_without_schema_cache() {
    use nara_render_data::RenderLayers;
    use nara_scene::cooked::CookedRegistry;

    const INNER: &str = "0193a100-1111-7000-8000-000000000007";
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Layers'\nversion = '0.1.0'\n[delivery]\nscenes = ['{ENTRY}']\n"
        ),
    )
    .unwrap();
    for (filename, id, importer, source) in [
        (
            "entry.scene.ron",
            ENTRY,
            "nara.scene",
            format!(
                r#"
Scene(version: 1, id: "0513a100-1111-7000-8000-000000000001",
    assets: {{"outer": (id: "{PREFAB}", hint: "outer.prefab.ron")}},
    entities: [
        (id: "0513a100-1111-7000-8000-000000000002", name: "Scene layers",
            components: {{"nara.RenderLayers": 4}}),
        (id: "0513a100-1111-7000-8000-000000000003", name: "Mount", prefab: "@outer"),
    ])"#
            ),
        ),
        (
            "outer.prefab.ron",
            PREFAB,
            "nara.prefab",
            format!(
                r#"
Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000004",
    assets: {{"inner": (id: "{INNER}", hint: "inner.prefab.ron")}},
    entities: [(id: "0513a100-1111-7000-8000-000000000005", name: "Inner mount", prefab: "@inner")])"#
            ),
        ),
        (
            "inner.prefab.ron",
            INNER,
            "nara.prefab",
            r#"
Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000006",
    entities: [(id: "0513a100-1111-7000-8000-000000000007", name: "Prefab layers",
        components: {"nara.RenderLayers": 32})])"#
                .into(),
        ),
    ] {
        fs::write(assets.join(filename), source).unwrap();
        fs::write(
            assets.join(format!("{filename}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    assert!(!project.join(SCHEMA_CACHE_PATH).exists());

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    let bytes = archive
        .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::Scene)
        .unwrap();
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<RenderLayers>()
        .unwrap();
    let mut world = nara_ecs::World::new();
    CookedScene::parse(&bytes)
        .unwrap()
        .instantiate(&mut world, &registry)
        .unwrap();
    let mut masks: Vec<_> = world
        .query::<&RenderLayers>()
        .iter(&world)
        .map(|layers| layers.0.bits())
        .collect();
    masks.sort_unstable();
    assert_eq!(masks, [4, 32]);

    use crate::source::{Inspection, inspection_catalog, load_prefab, read_scene_document};
    let index = Inspection::open(project).unwrap();
    let catalog = inspection_catalog(project, &mut Vec::new()).unwrap();
    let asset = index.resolve("entry.scene.ron").unwrap();
    let scene = read_scene_document(&index, asset, &catalog).unwrap();
    let expanded =
        nara_scene::authoring::prefab::expand_prefabs_for_editor(&scene, &catalog, |id| {
            load_prefab(&index, id, catalog.components())
        })
        .unwrap();
    let mut masks = expanded
        .document
        .entities
        .iter()
        .filter_map(|entity| {
            entity
                .typed::<RenderLayers>()
                .unwrap()
                .map(|layers| layers.0.bits())
        })
        .collect::<Vec<_>>();
    masks.sort_unstable();
    assert_eq!(masks, [4, 32]);
}

#[test]
fn packages_only_flattened_dependencies_and_caches_each_input_cut() {
    let temp = tempfile::tempdir().unwrap();
    fixture(temp.path());
    let builtins = nara_scene::authoring::builtin_component_schemas().unwrap();
    let catalog = ComponentSchemaCatalog::from_components(builtins).unwrap();
    let state = temp.path().join(PROJECT_STATE);
    fs::create_dir(&state).unwrap();
    fs::write(
        temp.path().join(SCHEMA_CACHE_PATH),
        catalog.to_json_string().unwrap(),
    )
    .unwrap();
    let cook = || {
        cook_project(
            temp.path(),
            ProjectTrust::Untrusted,
            || false,
            |_| {
                panic!("cached data cooking must not run a build");
            },
        )
        .unwrap()
    };
    let first = cook();
    assert_eq!(
        (first.assets, first.cache_hits, first.cache_misses),
        (4, 0, 4)
    );
    let first_bytes = fs::read(&first.archive).unwrap();
    let pack = NpakArchive::from_bytes(first_bytes.clone()).unwrap();
    assert_eq!(pack.entries().len(), 4);
    assert!(pack.entry(PREFAB.parse().unwrap()).is_none());
    assert!(pack.entry(UNUSED.parse().unwrap()).is_none());
    let bytes = pack
        .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::Scene)
        .unwrap();
    let scene = CookedScene::parse(&bytes).unwrap();
    assert_eq!(scene.entity_count(), 1);
    assert_eq!(
        scene.asset_dependencies(),
        &[
            AssetProductRef::primary(PNG.parse().unwrap()),
            AssetProductRef::primary(MATERIAL.parse().unwrap())
        ]
    );
    let image = pack
        .read_kind(PNG.parse().unwrap(), NpakEntryKind::Image)
        .unwrap();
    assert_eq!(&image[..4], b"NIMG");
    assert_eq!(
        pack.read_kind(SHADER.parse().unwrap(), NpakEntryKind::Shader)
            .unwrap(),
        VALID_SHADER.as_bytes()
    );

    let again = cook();
    assert_eq!((again.cache_hits, again.cache_misses), (4, 0));
    assert_eq!(first_bytes, fs::read(&again.archive).unwrap());

    let root = temp.path().join("assets");
    fs::rename(root.join("pixel.png"), root.join("renamed.png")).unwrap();
    fs::rename(root.join("pixel.png.meta"), root.join("renamed.png.meta")).unwrap();
    fs::rename(root.join("effect.2d.wgsl"), root.join("renamed.2d.wgsl")).unwrap();
    fs::rename(
        root.join("effect.2d.wgsl.meta"),
        root.join("renamed.2d.wgsl.meta"),
    )
    .unwrap();
    let moved = cook();
    assert_eq!((moved.cache_hits, moved.cache_misses), (4, 0));
    let moved_bytes = fs::read(&moved.archive).unwrap();
    assert_ne!(first_bytes, moved_bytes);
    let moved_pack = NpakArchive::from_bytes(moved_bytes.clone()).unwrap();
    let path = |name| nara_asset::AssetSourcePath::new(name).unwrap();
    assert_eq!(moved_pack.resolve_path(&path("pixel.png")), None);
    assert_eq!(
        moved_pack.resolve_path(&path("renamed.png")),
        Some(PNG.parse().unwrap())
    );
    assert_eq!(moved_pack.resolve_path(&path("effect.2d.wgsl")), None);
    assert_eq!(
        moved_pack.resolve_path(&path("renamed.2d.wgsl")),
        Some(SHADER.parse().unwrap())
    );
    let keys = |archive: &NpakArchive| {
        archive
            .entries()
            .iter()
            .map(|entry| entry.reference())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(keys(&pack), keys(&moved_pack));
    for entry in pack.entries() {
        let key = entry.reference();
        let moved = moved_pack.entry_product(key).unwrap();
        assert_eq!(
            (entry.kind, entry.compression),
            (moved.kind, moved.compression)
        );
        assert_eq!(
            moved_pack.read_product(key).unwrap(),
            pack.read_product(key).unwrap()
        );
    }

    let prefab = root.join("node.prefab.ron");
    let edited = fs::read_to_string(&prefab)
        .unwrap()
        .replace("(12.0, 8.0)", "(14.0, 8.0)");
    fs::write(prefab, edited).unwrap();
    let edited = cook();
    assert_eq!((edited.cache_hits, edited.cache_misses), (3, 1));
    let edited_bytes = fs::read(&edited.archive).unwrap();
    assert_ne!(moved_bytes, edited_bytes);

    fs::write(root.join("renamed.2d.wgsl"), "invalid WGSL").unwrap();
    let error = cook_project(temp.path(), ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(matches!(error, DeliveryError::Asset { id, .. } if id == SHADER.parse().unwrap()));
    assert_eq!(edited_bytes, fs::read(&edited.archive).unwrap());
}

#[test]
fn standalone_prefab_cooks_into_npak_and_loads_as_an_independent_instance() {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, Assets, RuntimeAssetSource, image::ImageAssetLoader,
        load_asset_sync,
    };
    use nara_core::{EntityUuid, Vec2};
    use nara_reflect::ComponentRegistryPlugin;
    use nara_render_2d::material::SpriteMaterialLoader;
    use nara_scene::{
        Name, PrefabAsset, PrefabInstantiateOptions, PrefabMember, PrefabOrigin, SceneManager,
        ScenePlugin, components::SpriteSource, cooked::CookedPrefab, instantiate_prefab_sync,
    };

    const STANDALONE: &str = "0193a100-1111-7000-8000-000000000007";
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fixture(project);
    fs::write(project.join("nara.toml"), format!(
        "[project]\nname = 'Prefab fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{STANDALONE}']\n",
    )).unwrap();
    let root = project.join("assets");
    fs::write(
        root.join("standalone.prefab.ron"),
        format!(
            r#"
Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000005",
    assets: {{"node": (id: "{PREFAB}", hint: "node.prefab.ron")}},
    entities: [
        (id: "0513a100-1111-7000-8000-000000000006", name: "Standalone", prefab: "@node"),
        (id: "0513a100-1111-7000-8000-000000000007", name: "Child",
         parent: Some("0513a100-1111-7000-8000-000000000006")),
    ])"#
        ),
    )
    .unwrap();
    fs::write(
        root.join("standalone.prefab.ron.meta"),
        format!(r#"AssetMeta(id: "{STANDALONE}", importer: "nara.prefab", settings: ())"#,),
    )
    .unwrap();
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let id: AssetId = STANDALONE.parse().unwrap();
    let root_uuid: EntityUuid = "0513a100-1111-7000-8000-000000000008".parse().unwrap();
    let first = cook().unwrap();
    assert_eq!(
        (first.assets, first.cache_hits, first.cache_misses),
        (4, 0, 4)
    );
    let bytes = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    assert!(archive.entry(ENTRY.parse().unwrap()).is_none());
    assert!(archive.entry(PREFAB.parse().unwrap()).is_none());
    assert_eq!(archive.entry(id).unwrap().kind.to_wire(), 20);
    let payload = archive.read_kind(id, NpakEntryKind::Prefab).unwrap();
    assert_eq!(&payload[..8], b"NPRF\x01\x00\x00\x00");
    let prefab = CookedPrefab::parse(&payload).unwrap();
    assert_eq!(prefab.entity_count(), 2);
    assert_eq!(
        prefab.asset_dependencies(),
        &[
            AssetProductRef::primary(PNG.parse().unwrap()),
            AssetProductRef::primary(MATERIAL.parse().unwrap()),
        ]
    );
    {
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
            .unwrap()
            .register_asset_loader(ImageAssetLoader)
            .unwrap()
            .register_asset_loader(SpriteMaterialLoader)
            .unwrap();
        app.set_asset_source(RuntimeAssetSource::from_npak(&first.archive).unwrap())
            .unwrap();
        let world = app.world_mut().unwrap();
        let handle = load_asset_sync::<PrefabAsset>(world, id).unwrap();
        let loaded = world.resource::<Assets<PrefabAsset>>().get(handle).unwrap();
        assert_eq!(loaded.bytes(), payload);
        let spawned = instantiate_prefab_sync(
            world,
            id,
            PrefabInstantiateOptions::default().with_instance_uuid(root_uuid),
        )
        .unwrap();
        assert_eq!(
            world.get::<Name>(spawned.root).unwrap().as_str(),
            "Standalone"
        );
        assert_eq!(
            world.get::<SpriteSource>(spawned.root).unwrap().size,
            Vec2::new(12.0, 8.0)
        );
        assert_eq!(
            world.get::<PrefabOrigin>(spawned.root),
            Some(&PrefabOrigin {
                prefab: id,
                instance_uuid: root_uuid
            })
        );
        assert_eq!(
            world.resource::<SceneManager>().entities(spawned.instance),
            Some(&spawned.entities)
        );
        let child = spawned
            .entities
            .iter()
            .find(|&(&uuid, _)| uuid != root_uuid)
            .unwrap()
            .1;
        assert_eq!(world.get::<PrefabMember>(*child).unwrap().root, root_uuid);
    }

    let warm = cook().unwrap();
    assert_eq!((warm.cache_hits, warm.cache_misses), (4, 0));
    assert_eq!(fs::read(&warm.archive).unwrap(), bytes);
    let nested_meta = root.join("node.prefab.ron.meta");
    let meta = fs::read_to_string(&nested_meta).unwrap();
    fs::write(
        &nested_meta,
        format!("{meta}\n// fingerprinted nested sidecar\n"),
    )
    .unwrap();
    let meta_edit = cook().unwrap();
    assert_eq!((meta_edit.cache_hits, meta_edit.cache_misses), (3, 1));
    assert_eq!(fs::read(&meta_edit.archive).unwrap(), bytes);

    let nested = root.join("node.prefab.ron");
    let source = fs::read_to_string(&nested)
        .unwrap()
        .replace("(12.0, 8.0)", "(14.0, 8.0)");
    fs::write(&nested, &source).unwrap();
    let edited = cook().unwrap();
    assert_eq!((edited.cache_hits, edited.cache_misses), (3, 1));
    let edited_bytes = fs::read(&edited.archive).unwrap();
    assert_ne!(edited_bytes, bytes);
    fs::write(
        &nested,
        source.replace(r#"image: "@pixel""#, r#"image: "@paint""#),
    )
    .unwrap();
    assert!(matches!(cook(), Err(DeliveryError::WrongProductKind {
        owner, reference, expected: NpakEntryKind::Image, actual: NpakEntryKind::Material,
    }) if owner == AssetProductRef::primary(id) && reference.source_id() == MATERIAL.parse().unwrap()));
    assert_eq!(fs::read(&edited.archive).unwrap(), edited_bytes);
}

#[test]
fn delivery_validates_auxiliary_prefab_slots_and_attributes_links_to_the_product() {
    use nara_asset::{ImportContext, ImportedBundle, ImportedProduct};
    use nara_core::{EntityUuid, Vec2};
    use nara_scene::{
        Name,
        authoring::{PrefabInstance, SceneEntity, TilemapSource},
        components::{SpriteAnimatorSource, SpriteSource},
        cook::cook_prefab,
    };

    #[derive(nara_ecs::Component, Schema)]
    #[schema(id = "test.Link", version = 1, transparent)]
    struct Target(EntityUuid);

    const SOURCE: &str = "0193a100-1111-7000-8000-000000000008";
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fixture(project);
    fs::write(project.join("nara.toml"), format!(
        "[project]\nname = 'Auxiliary prefab fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{SOURCE}']\n",
    )).unwrap();
    let assets = project.join("assets");
    let source_file = assets.join("bundle.fixture");
    let meta = format!(r#"AssetMeta(id: "{SOURCE}", importer: "fixture.bundle", settings: ())"#);
    fs::write(assets.join("bundle.fixture.meta"), &meta).unwrap();
    let meta = nara_asset::AssetMeta::from_ron(&meta).unwrap();
    let owner = ImportContext::new(&meta, "test")
        .named_subproduct("prefab")
        .unwrap();
    let source_id = owner.source_id();
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.bundle", "1", |bytes, context| {
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(context.source_id()),
                    NpakEntryKind::Raw,
                    b"fixture bundle".to_vec(),
                    Vec::new(),
                ),
                vec![ImportedProduct::new(
                    context.named_subproduct("prefab")?,
                    NpakEntryKind::Prefab,
                    bytes.to_vec(),
                    Vec::new(),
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

    let mut document = SceneDocument::new("0513a100-1111-7000-8000-000000000001".parse().unwrap());
    let mut root = SceneEntity::new(
        "0513a100-1111-7000-8000-000000000002".parse().unwrap(),
        "Root",
    );
    root.set(&SpriteSource {
        image: Some(MATERIAL.parse().unwrap()),
        ..Default::default()
    })
    .unwrap();
    for id in [
        "0513a100-1111-7000-8000-000000000003",
        "0513a100-1111-7000-8000-000000000004",
    ] {
        let mut child = SceneEntity::new(id.parse().unwrap(), "Child");
        child.parent = Some(root.id);
        document.entities.push(child);
    }
    document.entities.push(root);
    let cooked = cook_prefab(
        source_id,
        &document,
        &ComponentSchemaCatalog::default(),
        |_| Err("unexpected prefab"),
    )
    .unwrap();
    let slots =
        44 + 32 * (cooked.asset_dependencies.len() + cooked.deferred_asset_dependencies.len());
    let mut collision = cooked.bytes.clone();
    collision.copy_within(slots + 64..slots + 80, slots + 104);
    fs::write(&source_file, collision).unwrap();
    assert!(
        matches!(cook(), Err(DeliveryError::Asset { id, message, .. }) if id == source_id && message.contains("repeats segment"))
    );

    fs::write(&source_file, cooked.bytes).unwrap();
    assert!(matches!(cook(), Err(DeliveryError::WrongProductKind {
        owner: actual_owner, reference, expected: NpakEntryKind::Image, actual: NpakEntryKind::Material,
    }) if actual_owner == owner && reference == AssetProductRef::primary(MATERIAL.parse().unwrap())));

    let mut delegated = SceneDocument::new(document.id);
    let mut mount = SceneEntity::new(document.entities.last().unwrap().id, "Delegated root");
    mount.prefab = Some(PrefabInstance::new(PREFAB.parse().unwrap()));
    mount.set(&Target(document.entities[0].id)).unwrap();
    delegated.entities.push(mount);
    let catalog =
        ComponentSchemaCatalog::from_components([Target::type_schema().unwrap()]).unwrap();
    let mut bogus_binding = cook_prefab(source_id, &delegated, &catalog, |_| {
        Ok::<_, &str>(document.clone())
    })
    .unwrap()
    .bytes;
    // Give the root binding a known component with a non-reference root and keep its wire length.
    let component = Target::COMPONENT_ID.as_bytes();
    let offset = bogus_binding
        .windows(component.len())
        .position(|bytes| bytes == component)
        .unwrap();
    let end = offset + component.len();
    assert_eq!(&bogus_binding[end..end + 7], b"\x06<root>");
    bogus_binding[offset..end].copy_from_slice(Name::COMPONENT_ID.as_bytes());
    fs::write(&source_file, bogus_binding).unwrap();
    assert!(
        matches!(cook(), Err(DeliveryError::Asset { id, message, .. })
        if id == source_id && message.contains("NPRF mount binding does not select an entity reference"))
    );

    let tileset = "0193a100-1111-7000-8000-000000000022";
    let frames = "0193a100-1111-7000-8000-000000000023";
    for (name, id, importer, source) in [
        ("walls.tileset.ron", tileset, "nara.tileset", format!(r#"TileSet(image: "{PNG}", layout: (tile_size: (1.0, 1.0), columns: 1, rows: 1), tiles: [(solid: true)])"#)),
        ("actor.flipbook.ron", frames, "nara.sprite-animation", r#"(clips: [(name: "idle", mode: once, frames: [(min: (0.0, 0.0), size: (1.0, 1.0), duration_nanos: 100000000)])])"#.into()),
    ] {
        fs::write(assets.join(name), source).unwrap();
        fs::write(assets.join(format!("{name}.meta")), format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#)).unwrap();
    }
    let mut tilemap = TilemapSource {
        tileset: tileset.parse().unwrap(),
        tile_size: Vec2::ONE,
        width: 1,
        height: 1,
        origin_x: 0,
        origin_y: 0,
        layer: 0,
        cells: vec![2].into(),
    };
    let root = document.entities.last_mut().unwrap();
    root.components
        .remove(&ComponentTypeId::new(SpriteSource::COMPONENT_ID));
    root.set(&tilemap).unwrap();
    root.set(&SpriteAnimatorSource {
        set: frames.parse().unwrap(),
        clip: "missing".into(),
    })
    .unwrap();
    let assert_content_error = |document: &SceneDocument, detail: &str| {
        let cooked = cook_prefab(
            source_id,
            document,
            &ComponentSchemaCatalog::default(),
            |_| Err("unexpected prefab"),
        )
        .unwrap();
        fs::write(&source_file, cooked.bytes).unwrap();
        let Err(DeliveryError::Asset { id, message, .. }) = cook() else {
            panic!("expected content error for {owner}");
        };
        assert_eq!(id, source_id);
        assert!(message.contains(&owner.to_string()), "{message}");
        assert!(message.contains(detail), "{message}");
    };
    assert_content_error(&document, "selects tile 2");
    tilemap.cells.0[0] = 1;
    document.entities.last_mut().unwrap().set(&tilemap).unwrap();
    assert_content_error(&document, r#"unknown clip "missing""#);
}

#[test]
fn cook_requires_the_prefab_importer_for_instance_sources() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let archive = fs::read(&report.archive).unwrap();

    let sidecar = project.join("assets/node.prefab.ron.meta");
    let original = fs::read_to_string(&sidecar).unwrap();
    fs::write(&sidecar, original.replace("nara.prefab", "fixture.prefab")).unwrap();
    assert!(matches!(
        cook(),
        Err(DeliveryError::Prefab(error)) if matches!(
            error.as_ref(),
            PrefabError::Load { asset, message }
            if *asset == PREFAB.parse().unwrap()
                && message.contains("expected nara.prefab")
                && message.contains("found fixture.prefab")
        )
    ));
    assert_eq!(fs::read(report.archive).unwrap(), archive);
}

#[test]
fn untrusted_cook_leaves_missing_sidecars_for_explicit_discovery() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    fs::write(project.join("Cargo.toml"), "[package]\nname = 'fixture'\n").unwrap();
    let source = project.join("assets/unused.txt");
    let sidecar = source.with_file_name("unused.txt.meta");
    fs::remove_file(&sidecar).unwrap();
    let cook = |trust| cook_project(project, trust, || false, |_| panic!("unexpected build"));

    assert!(matches!(
        cook(ProjectTrust::Untrusted),
        Err(DeliveryError::AssetScan(AssetScanError::MissingSidecar { path }))
            if path.as_str() == "assets/unused.txt"
    ));
    assert!(!sidecar.exists());
    assert_eq!(fs::read(&source).unwrap(), b"unused");
    assert!(!project.join(PROJECT_STATE).exists());

    let trusted = cook(ProjectTrust::Trusted).unwrap();
    let discovered = fs::read(&sidecar).unwrap();
    assert_eq!(
        trusted.archive,
        project.canonicalize().unwrap().join(".nara/game.npak")
    );
    let offline = cook(ProjectTrust::Untrusted).unwrap();
    assert_eq!((offline.assets, offline.cache_hits), (4, 4));
    assert_eq!(fs::read(sidecar).unwrap(), discovered);
    assert_eq!(fs::read(source).unwrap(), b"unused");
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
    fs::create_dir(project.join(PROJECT_STATE)).unwrap();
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
fn export_guards_destination_and_trust_before_running_cargo() {
    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("existing");
    fs::create_dir(&output).unwrap();
    let present = output.join("present.txt");
    fs::write(&present, "keep me").unwrap();
    let export = |target, trust| {
        export_project_for_target(
            temp.path(),
            &output,
            crate::delivery::ExportOptions {
                target,
                ..Default::default()
            },
            trust,
            || false,
            |_| panic!("unexpected build"),
        )
    };
    for target in [ExportTarget::Host, ExportTarget::Web] {
        assert!(matches!(
            export(target, ProjectTrust::Untrusted).unwrap_err(),
            DeliveryError::UntrustedProject
        ));
        assert!(matches!(
            export(target, ProjectTrust::Trusted).unwrap_err(),
            DeliveryError::DestinationExists(_)
        ));
    }
    assert_eq!(fs::read_to_string(present).unwrap(), "keep me");
    let cancelled = temp.path().join("cancelled");
    assert!(
        export_project_for_target(
            temp.path(),
            &cancelled,
            crate::delivery::ExportOptions {
                target: ExportTarget::Web,
                ..Default::default()
            },
            ProjectTrust::Trusted,
            || true,
            |_| panic!("unexpected build"),
        )
        .unwrap_err()
        .is_interrupted()
    );
    assert!(!cancelled.exists());
    assert!(
        cook_project(temp.path(), ProjectTrust::Untrusted, || true, |_| {})
            .unwrap_err()
            .is_interrupted()
    );
}

#[test]
fn web_export_stages_nested_static_files_and_boot_metadata() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    let staging = project.join("staging");
    fs::create_dir(&staging).unwrap();
    for (path, bytes) in [
        ("_framework/dotnet.js", b"export {};".as_slice()),
        ("_framework/runtime/guest.wasm", b"\0asm\x01\0\0\0"),
        (
            "scripts/boot&guest.js",
            b"export async function beforeInit(boot) {}",
        ),
    ] {
        let file = project.join("web/static").join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
    let manifest = nara_manifest::ProjectManifest::parse_toml(
        "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nweb_static_dir = 'web/static'\nweb_boot_module = 'scripts/boot&guest.js'\nextra_files = ['missing-desktop-library.dll']\n",
    ).unwrap();
    let profile = manifest.delivery.unwrap();
    assert_eq!(
        profile.web_boot_module.as_deref(),
        Some("./scripts/boot&guest.js")
    );
    web::stage_page(
        project,
        &staging,
        &profile,
        &manifest.project.name,
        &mut || false,
    )
    .unwrap();

    let html = fs::read_to_string(staging.join("index.html")).unwrap();
    assert!(
        html.contains(r#"<meta name="nara-boot-module" content="./scripts/boot&amp;guest.js" />"#)
    );
    assert!(html.contains(r#"<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover" />"#));
    for path in [
        "_framework/dotnet.js",
        "_framework/runtime/guest.wasm",
        "scripts/boot&guest.js",
    ] {
        assert_eq!(
            fs::read(staging.join(path)).unwrap(),
            fs::read(project.join("web/static").join(path)).unwrap()
        );
    }
}

#[test]
fn web_export_rejects_invalid_static_configuration_before_running_tools() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    let output = project.join("exported");
    let static_dir = project.join("static");
    let manifest = project.join("nara.toml");
    fs::create_dir(&static_dir).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let export = |delivery: &str| {
        fs::write(
            &manifest,
            format!("[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\n{delivery}\n"),
        )
        .unwrap();
        let error = export_project_for_target(
            project,
            &output,
            crate::delivery::ExportOptions {
                target: ExportTarget::Web,
                ..Default::default()
            },
            ProjectTrust::Trusted,
            || false,
            |_| panic!("invalid static configuration must fail before tools run"),
        )
        .unwrap_err();
        assert!(!output.exists());
        error
    };
    for directory in [
        "",
        "../escape",
        "web/../escape",
        "/absolute",
        "C:/absolute",
        "web/.private",
    ] {
        assert!(
            export(&format!("web_static_dir = '{directory}'"))
                .to_string()
                .contains("web_static_dir")
        );
    }
    for module in [
        "../escape.js",
        "https://example.com/guest.js",
        "//example.com/guest.js",
        "./my guest.js",
        "./scripts/%2e%2e/boot.js",
    ] {
        assert!(
            export(&format!(
                "web_static_dir = 'static'\nweb_boot_module = '{module}'"
            ))
            .to_string()
            .contains("web_boot_module")
        );
    }
    assert!(matches!(
        export("web_boot_module = './guest.js'"),
        DeliveryError::WebBootRequiresStaticDir
    ));
    assert!(
        matches!(export("web_static_dir = 'static'\nweb_boot_module = './guest.js'"), DeliveryError::MissingWebBootModule(module) if module == "./guest.js")
    );

    for reserved in [
        "Boot.JS",
        "INDEX.HTML",
        "game.npak",
        "Package.JSON",
        "SnIpPeTs",
    ] {
        let path = static_dir.join(reserved);
        if reserved == "SnIpPeTs" {
            fs::create_dir(&path).unwrap();
            fs::write(path.join("hook.js"), b"export {};").unwrap();
        } else {
            fs::write(&path, b"plugin file").unwrap();
        }
        let error = export("web_static_dir = 'static'");
        assert!(
            matches!(&error, DeliveryError::WebStatic { path, .. } if path.ends_with(reserved))
        );
        assert!(error.to_string().contains("reserved"), "{error}");
        if reserved != "SnIpPeTs" {
            fs::remove_file(path).unwrap();
        }
    }
}

#[test]
fn web_feature_overrides_preserve_binary_requirements_and_can_be_empty() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname = 'fixture'\n[[bin]]\nname = 'game'\nrequired-features = ['runtime']\n",
    )
    .unwrap();
    let package = CargoPackage::read(root.path()).unwrap();
    let manifest =
        "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nfeatures = ['native']\n";
    for (override_field, expected) in [
        ("", &["native", "runtime"][..]),
        ("web_features = []", &["runtime"][..]),
        (
            "web_features = ['browser', 'runtime']",
            &["browser", "runtime"][..],
        ),
    ] {
        let profile =
            nara_manifest::ProjectManifest::parse_toml(&format!("{manifest}{override_field}"))
                .unwrap()
                .delivery
                .unwrap();
        let features =
            |target: ExportTarget| build_features(&package, "game", target.features(&profile));
        assert_eq!(features(ExportTarget::Host), ["native", "runtime"]);
        assert_eq!(features(ExportTarget::Web), expected);
    }
}

#[test]
fn publication_moves_the_complete_directory_and_excludes_a_concurrent_destination() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join("staging");
    let destination = root.path().join("output");
    fs::create_dir(&staging).unwrap();
    fs::create_dir(&destination).unwrap();
    fs::write(staging.join("game"), "exe").unwrap();
    fs::write(staging.join(GAME_ARCHIVE), "assets").unwrap();
    assert!(publish::directory(&staging, &destination).is_err());
    assert!(fs::read_dir(&destination).unwrap().next().is_none());
    fs::remove_dir(&destination).unwrap();
    publish::directory(&staging, &destination).unwrap();
    assert!(!staging.exists());
    assert_eq!(fs::read_to_string(destination.join("game")).unwrap(), "exe");
    assert_eq!(
        fs::read_to_string(destination.join(GAME_ARCHIVE)).unwrap(),
        "assets"
    );
}

#[test]
fn schema_selection_respects_cargo_auto_targets_and_caches_the_release_profile() {
    let root = tempfile::tempdir().unwrap();
    let cargo = root.path().join("Cargo.toml");
    let source = root.path().join("src/bin/nara_schema");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("main.rs"), "fn main() {}\n").unwrap();
    let manifest = "[package]\nname = 'fixture'\nversion = '0.1.0'\n";
    fs::write(&cargo, manifest).unwrap();
    let first = CargoPackage::read(root.path()).unwrap();
    assert!(first.has_binary(root.path(), SCHEMA_BINARY));
    fs::write(&cargo, format!("{manifest}autobins = false\n")).unwrap();
    let second = CargoPackage::read(root.path()).unwrap();
    assert!(!second.has_binary(root.path(), SCHEMA_BINARY));
    assert_ne!(
        schema_cache_path(ExportTarget::Host, "fixture", "game", &["desktop"]),
        schema_cache_path(ExportTarget::Host, "fixture", "game", &["arena", "desktop"])
    );
}

fn fixture(project: &Path) {
    fs::write(project.join("nara.toml"), format!("[project]\nname = \"Fixture\"\nversion = \"0.1.0\"\n[delivery]\nscenes = [\"{ENTRY}\"]\n")).unwrap();
    let root = project.join("assets");
    fs::create_dir(&root).unwrap();
    let put = |name: &str, id: &str, importer: &str, bytes: &[u8]| {
        fs::write(root.join(name), bytes).unwrap();
        fs::write(
            root.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    };
    put(
        "entry.scene.ron",
        ENTRY,
        "nara.scene",
        format!(
            r#"
Scene(version: 1, id: "0513a100-1111-7000-8000-000000000001",
    assets: {{"node": (id: "{PREFAB}", hint: "node.prefab.ron")}},
    entities: [(id: "0513a100-1111-7000-8000-000000000002", name: "Node", prefab: "@node")])"#
        )
        .as_bytes(),
    );
    put("node.prefab.ron", PREFAB, "nara.prefab", format!(r#"
Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000003",
    assets: {{"pixel": (id: "{PNG}", hint: "pixel.png"), "paint": (id: "{MATERIAL}", hint: "effect.mat2d.ron")}},
    entities: [(id: "0513a100-1111-7000-8000-000000000004", name: "Sprite",
        components: {{"nara.SpriteSource": (size: (12.0, 8.0), image: "@pixel", material: "@paint")}})])"#).as_bytes());
    put(
        "pixel.png",
        PNG,
        "nara.image",
        include_bytes!("../../../../../reference-game/assets/power-cell.png"),
    );
    put(
        "effect.mat2d.ron",
        MATERIAL,
        "nara.material",
        format!(r#"SpriteMaterial(shader: "{SHADER}")"#).as_bytes(),
    );
    put(
        "effect.2d.wgsl",
        SHADER,
        "nara.shader",
        VALID_SHADER.as_bytes(),
    );
    put("unused.txt", UNUSED, "nara.raw", b"unused");
}

#[test]
fn cook_validates_builtin_render_ui_particle_and_stream_audio_links_for_scenes_and_prefabs() {
    use nara_asset::{
        AssetMeta, ImportContext, ImportedBundle, ImportedProduct,
        model::{
            Material3dAsset, Material3dDescriptor, MeshAsset, ModelAsset, ModelNode, ModelPrimitive,
        },
    };
    use nara_audio::AudioStreamPlayer;
    use nara_core::{Affine3A, DocumentId, EntityUuid, Vec2, Vec3};
    use nara_render_data::{
        LodGroup3d, LodLevel3d, ParticleEmitter2d, ParticleEmitterConfig, WorldUi3d,
        WorldUiResolution,
    };
    use nara_scene::authoring::{SceneDocument, SceneEntity};
    use nara_scene::cooked::{CookedPrefab, CookedScene};

    const MODEL: &str = "0513a100-1111-7000-8000-000000000040";
    const FRET: &str = "0513a100-1111-7000-8000-000000000041";
    const OGG: &str = "0513a100-1111-7000-8000-000000000042";
    const WAV: &str = "0513a100-1111-7000-8000-000000000043";
    const RUNTIME_PREFAB: &str = "0513a100-1111-7000-8000-000000000044";
    const NODE: &str = "0513a100-1111-7000-8000-000000000045";

    fn minimal_pcm_wav() -> Vec<u8> {
        let pcm: [u8; 4] = [0, 8, 0, 16];
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1_u16.to_le_bytes()); // mono
        wav.extend_from_slice(&48_000_u32.to_le_bytes());
        wav.extend_from_slice(&(48_000_u32 * 2).to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);
        wav
    }

    let model_meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id: "{MODEL}", importer: "fixture.lod_model", settings: ())"#
    ))
    .unwrap();
    let model_ctx = ImportContext::new(&model_meta, "test");
    let mesh_ref = model_ctx.named_subproduct("mesh").unwrap();
    let material3d_ref = model_ctx.named_subproduct("mat").unwrap();
    let png_ref = AssetProductRef::primary(PNG.parse().unwrap());
    let material2d_ref = AssetProductRef::primary(MATERIAL.parse().unwrap());
    let fret_ref = AssetProductRef::primary(FRET.parse().unwrap());
    let ogg_id: AssetId = OGG.parse().unwrap();
    let wav_id: AssetId = WAV.parse().unwrap();
    let png_id: AssetId = PNG.parse().unwrap();
    let entity_id: EntityUuid = NODE.parse().unwrap();

    let build_importers = || {
        let mut importers = default_importers().unwrap();
        importers
            .register_adapter("fixture.lod_model", "1", |_bytes, context| {
                let mesh_ref = context.named_subproduct("mesh")?;
                let mat_ref = context.named_subproduct("mat")?;
                let mesh = MeshAsset::new(
                    vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                    vec![0, 1, 2],
                    Default::default(),
                )
                .unwrap();
                let material = Material3dAsset::new(Material3dDescriptor::default()).unwrap();
                let model = ModelAsset::new(vec![ModelNode {
                    id: "0193a100-1111-7000-8000-000000000081".parse().unwrap(),
                    name: "LodModel".into(),
                    parent: None,
                    local_transform: Affine3A::IDENTITY,
                    primitives: vec![ModelPrimitive {
                        mesh: mesh_ref,
                        material: Some(mat_ref),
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
                        vec![mesh_ref, mat_ref],
                    ),
                    vec![
                        ImportedProduct::new(
                            mesh_ref,
                            NpakEntryKind::Mesh,
                            mesh.encode_cooked().unwrap(),
                            Vec::new(),
                        ),
                        ImportedProduct::new(
                            mat_ref,
                            NpakEntryKind::Material3d,
                            material.encode_cooked().unwrap(),
                            Vec::new(),
                        ),
                    ],
                )
                .map_err(nara_asset::ImportError::adapter)
            })
            .unwrap();
        importers
    };

    let valid_lod = LodGroup3d {
        levels: vec![LodLevel3d {
            max_distance: Some(15.0),
            mesh: mesh_ref,
            material: Some(material3d_ref),
        }],
        hysteresis: 0.5,
    };
    let valid_ui = WorldUi3d::from_document(
        fret_ref,
        Vec2::ONE,
        WorldUiResolution {
            width: 128,
            height: 64,
        },
    )
    .with_template("Hud");
    let valid_particles = ParticleEmitter2d::new(ParticleEmitterConfig {
        texture: Some(png_ref),
        ..Default::default()
    })
    .unwrap();
    let valid_stream = AudioStreamPlayer::new(ogg_id);

    let schemas = crate::schema::scene_schemas(&ComponentSchemaCatalog::default()).unwrap();

    for as_prefab in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        fixture(project);
        let root = project.join("assets");
        let put = |name: &str, id: &str, importer: &str, bytes: &[u8]| {
            fs::write(root.join(name), bytes).unwrap();
            fs::write(
                root.join(format!("{name}.meta")),
                format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
            )
            .unwrap();
        };
        put("lod.shape", MODEL, "fixture.lod_model", b"lod");
        put(
            "hud.fret",
            FRET,
            "nara.fret",
            br#"
@fret(1)
template Hud {
    box { key: "panel"; width: 8px; height: 8px }
}
"#,
        );
        put(
            "stream.ogg",
            OGG,
            "nara.audio",
            include_bytes!("../../../../../reference-game-3d/assets/music-idle.ogg"),
        );
        put("sfx.wav", WAV, "nara.audio", &minimal_pcm_wav());

        let (owner_id, filename, importer, manifest) = if as_prefab {
            (
                RUNTIME_PREFAB.parse::<AssetId>().unwrap(),
                "bundle.prefab.ron",
                "nara.prefab",
                format!(
                    "[project]\nname = \"Links\"\nversion = \"0.1.0\"\n[delivery]\nscenes = []\nassets = [\"{RUNTIME_PREFAB}\"]\n"
                ),
            )
        } else {
            (
                ENTRY.parse::<AssetId>().unwrap(),
                "entry.scene.ron",
                "nara.scene",
                format!(
                    "[project]\nname = \"Links\"\nversion = \"0.1.0\"\n[delivery]\nscenes = [\"{ENTRY}\"]\n"
                ),
            )
        };
        let owner = AssetProductRef::primary(owner_id);
        fs::write(project.join("nara.toml"), manifest).unwrap();

        let write_doc = |row: SceneEntity| {
            let mut doc =
                SceneDocument::new(DocumentId::try_from_uuid(owner_id.as_uuid()).unwrap());
            doc.entities.push(row);
            let ron = doc.to_ron_with(&schemas).unwrap();
            put(filename, &owner_id.to_string(), importer, ron.as_bytes());
        };
        let cook = || {
            cook_project_with_importers(
                project,
                ProjectTrust::Untrusted,
                build_importers(),
                || false,
                |_| {},
            )
        };

        // Positive case: all four new components cook cleanly and package the deferred Ogg Vorbis.
        let mut row = SceneEntity::new(entity_id, "Valid Builtins");
        row.set(&valid_lod).unwrap();
        row.set(&valid_ui).unwrap();
        row.set(&valid_particles).unwrap();
        row.set(&valid_stream).unwrap();
        write_doc(row);
        let report = cook().unwrap();
        let archive = NpakArchive::from_bytes(fs::read(&report.archive).unwrap()).unwrap();
        assert!(archive.entry(ogg_id).is_some(), "deferred Vorbis packaged");
        let payload = archive
            .read_kind(
                owner_id,
                if as_prefab {
                    NpakEntryKind::Prefab
                } else {
                    NpakEntryKind::Scene
                },
            )
            .unwrap();
        if as_prefab {
            let prefab = CookedPrefab::parse(&payload).unwrap();
            assert!(
                !prefab
                    .asset_dependencies()
                    .contains(&AssetProductRef::primary(ogg_id))
            );
            assert_eq!(
                prefab.deferred_asset_dependencies(),
                &[AssetProductRef::primary(ogg_id)]
            );
        } else {
            let scene = CookedScene::parse(&payload).unwrap();
            assert!(
                !scene
                    .asset_dependencies()
                    .contains(&AssetProductRef::primary(ogg_id))
            );
            assert_eq!(
                scene.deferred_asset_dependencies(),
                &[AssetProductRef::primary(ogg_id)]
            );
        }

        // Negative 1: LodGroup3d mesh -> Image rejected.
        let mut row = SceneEntity::new(entity_id, "Bad LOD Mesh");
        row.set(&LodGroup3d {
            levels: vec![LodLevel3d {
                max_distance: Some(10.0),
                mesh: png_ref,
                material: None,
            }],
            hysteresis: 0.0,
        })
        .unwrap();
        write_doc(row);
        assert!(matches!(
            cook(),
            Err(DeliveryError::WrongProductKind {
                owner: actual_owner,
                reference,
                expected: NpakEntryKind::Mesh,
                actual: NpakEntryKind::Image,
            }) if actual_owner == owner && reference == png_ref
        ));

        // Negative 2: LodGroup3d material -> Image rejected.
        let mut row = SceneEntity::new(entity_id, "Bad LOD Material");
        row.set(&LodGroup3d {
            levels: vec![LodLevel3d {
                max_distance: Some(10.0),
                mesh: mesh_ref,
                material: Some(png_ref),
            }],
            hysteresis: 0.0,
        })
        .unwrap();
        write_doc(row);
        assert!(matches!(
            cook(),
            Err(DeliveryError::WrongProductKind {
                owner: actual_owner,
                reference,
                expected: NpakEntryKind::Material3d,
                actual: NpakEntryKind::Image,
            }) if actual_owner == owner && reference == png_ref
        ));

        // Negative 3: WorldUi3d Document.asset -> Image rejected.
        let mut row = SceneEntity::new(entity_id, "Bad World UI");
        row.set(&WorldUi3d::from_document(
            png_ref,
            Vec2::ONE,
            WorldUiResolution {
                width: 64,
                height: 64,
            },
        ))
        .unwrap();
        write_doc(row);
        assert!(matches!(
            cook(),
            Err(DeliveryError::WrongProductKind {
                owner: actual_owner,
                reference,
                expected: NpakEntryKind::FretBundle,
                actual: NpakEntryKind::Image,
            }) if actual_owner == owner && reference == png_ref
        ));

        // Negative 4: ParticleEmitter2d texture -> Material rejected.
        let mut row = SceneEntity::new(entity_id, "Bad Particle Texture");
        row.set(
            &ParticleEmitter2d::new(ParticleEmitterConfig {
                texture: Some(material2d_ref),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        write_doc(row);
        assert!(matches!(
            cook(),
            Err(DeliveryError::WrongProductKind {
                owner: actual_owner,
                reference,
                expected: NpakEntryKind::Image,
                actual: NpakEntryKind::Material,
            }) if actual_owner == owner && reference == material2d_ref
        ));

        // Negative 5: AudioStreamPlayer clip -> Image rejected.
        let mut row = SceneEntity::new(entity_id, "Bad Stream Kind");
        row.set(&AudioStreamPlayer::new(png_id)).unwrap();
        write_doc(row);
        assert!(matches!(
            cook(),
            Err(DeliveryError::WrongProductKind {
                owner: actual_owner,
                reference,
                expected: NpakEntryKind::Audio,
                actual: NpakEntryKind::Image,
            }) if actual_owner == owner && reference == png_ref
        ));

        // Negative 6: AudioStreamPlayer clip -> PCM WAV rejected with entity, field, and owner.
        let mut row = SceneEntity::new(entity_id, "Bad Stream Codec");
        row.set(&AudioStreamPlayer::new(wav_id)).unwrap();
        write_doc(row);
        let Err(DeliveryError::Asset { id, message, .. }) = cook() else {
            panic!("expected PCM WAV stream rejection for as_prefab={as_prefab}");
        };
        assert_eq!(id, owner_id);
        assert!(message.contains(&entity_id.to_string()), "{message}");
        assert!(message.contains("clip"), "{message}");
        assert!(message.contains(&owner.to_string()), "{message}");
        assert!(message.contains("Ogg Vorbis"), "{message}");
    }

    // Custom importer emitting a cooked NSCN must run the exact same link & Vorbis checks.
    {
        const CUSTOM_SCENE: &str = "0513a100-1111-7000-8000-000000000046";
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        fixture(project);
        let root = project.join("assets");
        fs::write(root.join("sfx.wav"), minimal_pcm_wav()).unwrap();
        fs::write(
            root.join("sfx.wav.meta"),
            format!(r#"AssetMeta(id: "{WAV}", importer: "nara.audio", settings: ())"#),
        )
        .unwrap();
        fs::write(root.join("generated.custom"), b"gen").unwrap();
        fs::write(
            root.join("generated.custom.meta"),
            format!(
                r#"AssetMeta(id: "{CUSTOM_SCENE}", importer: "fixture.custom_scene", settings: ())"#
            ),
        )
        .unwrap();
        fs::write(
            project.join("nara.toml"),
            format!("[project]\nname = \"CustomScene\"\nversion = \"0.1.0\"\n[delivery]\nscenes = []\nassets = [\"{CUSTOM_SCENE}\"]\n"),
        )
        .unwrap();

        let custom_id: AssetId = CUSTOM_SCENE.parse().unwrap();
        let mut doc = SceneDocument::new(DocumentId::try_from_uuid(custom_id.as_uuid()).unwrap());
        let mut row = SceneEntity::new(entity_id, "Custom Bad Stream");
        row.set(&AudioStreamPlayer::new(wav_id)).unwrap();
        doc.entities.push(row);
        let catalog = ComponentSchemaCatalog::from_components(schemas.clone()).unwrap();
        let cooked_bytes = nara_scene::cook::cook_flattened_scene(&doc, &catalog)
            .unwrap()
            .bytes;

        let mut custom_importers = default_importers().unwrap();
        custom_importers
            .register_adapter("fixture.custom_scene", "1", move |_, context| {
                ImportedBundle::new(
                    ImportedProduct::new(
                        AssetProductRef::primary(context.source_id()),
                        NpakEntryKind::Scene,
                        cooked_bytes.clone(),
                        Vec::new(),
                    ),
                    Vec::new(),
                )
                .map_err(nara_asset::ImportError::adapter)
            })
            .unwrap();
        let Err(DeliveryError::Asset { id, message, .. }) = cook_project_with_importers(
            project,
            ProjectTrust::Untrusted,
            custom_importers,
            || false,
            |_| {},
        ) else {
            panic!("expected custom NSCN importer AudioStreamPlayer WAV rejection");
        };
        assert_eq!(id, custom_id);
        assert!(message.contains("Ogg Vorbis"), "{message}");
    }
}

#[test]
fn wave6_loc_table_audiomix_and_nimg_v1_cook_and_pack_end_to_end() {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetStates, Assets, RuntimeAssetSource, load_asset_sync,
    };
    use nara_audio::{AudioMixAsset, AudioPlugin};
    use nara_content::{
        loc::{LocaleId, LocalizationCatalog, LocalizationPlugin},
        table::{DataTableAsset, DataTablePlugin, TableKey},
    };

    const LOC_ID: &str = "0193a100-6666-7000-8000-000000000001";
    const TABLE_ID: &str = "0193a100-6666-7000-8000-000000000002";
    const MIX_ID: &str = "0193a100-6666-7000-8000-000000000003";
    const ICON_ID: &str = "0193a100-6666-7000-8000-000000000004";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir_all(&assets).unwrap();

    fs::write(
        assets.join("icon.png"),
        include_bytes!("../../../../../reference-game/assets/power-cell.png"),
    )
    .unwrap();
    fs::write(
        assets.join("icon.png.meta"),
        format!(r#"AssetMeta(id: "{ICON_ID}", importer: "nara.image", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("en.loc.ron"),
        r#"(
    version: 1,
    locale: "en-US",
    fallbacks: [],
    entries: {
        "ui.hello": Text("Hello, {name}!"),
    },
)"#,
    )
    .unwrap();
    fs::write(
        assets.join("en.loc.ron.meta"),
        format!(r#"AssetMeta(id: "{LOC_ID}", importer: "nara.localization", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("items.table.ron"),
        format!(
            r#"(
    version: 1,
    table_id: "items",
    primary_key: "id",
    columns: [
        (name: "id", kind: String),
        (name: "icon", kind: AssetRef, required: true),
    ],
    rows: [
        {{
            "id": "cell",
            "icon": "{ICON_ID}",
        }},
    ],
)"#
        ),
    )
    .unwrap();
    fs::write(
        assets.join("items.table.ron.meta"),
        format!(r#"AssetMeta(id: "{TABLE_ID}", importer: "nara.data-table", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("main.audiomix.ron"),
        r#"AudioMixSource(
    version: 1,
    master_volume: 1.0,
    master_limiter: Some((
        ceiling_db: -0.5,
        lookahead_ms: 5.0,
        attack_ms: 2.0,
        release_ms: 60.0,
        enabled: true,
    )),
    master_effects: [],
    sends: [
        (name: "room", config: (feedback: 0.5, damping: 0.4, stereo_width: 1.0, pre_filter_hz: None, gain: 0.8)),
    ],
    buses: [
        (name: "sfx", volume: 0.9, effects: [], send_levels: {"room": 0.25}, ducking: None),
    ],
    snapshots: {},
)"#,
    )
    .unwrap();
    fs::write(
        assets.join("main.audiomix.ron.meta"),
        format!(r#"AssetMeta(id: "{MIX_ID}", importer: "nara.audio-mix", settings: ())"#),
    )
    .unwrap();

    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = \"Wave6Delivery\"\nversion = \"0.1.0\"\n[delivery]\nscenes = []\nassets = [\"{LOC_ID}\", \"{TABLE_ID}\", \"{MIX_ID}\"]\n"
        ),
    )
    .unwrap();

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    // Table pulls icon.png into the cooked archive automatically.
    assert_eq!(report.assets, 4);
    let archive = NpakArchive::open(&report.archive).unwrap();
    let icon_bytes = archive
        .read_kind(ICON_ID.parse().unwrap(), NpakEntryKind::Image)
        .unwrap();
    assert_eq!(&icon_bytes[..6], b"NIMG\x01\x00");

    let loc_bytes = archive
        .read_kind(LOC_ID.parse().unwrap(), NpakEntryKind::LocalizationCatalog)
        .unwrap();
    assert_eq!(&loc_bytes[..6], b"NLOC\x01\x00");
    let loc = LocalizationCatalog::from_cooked(&loc_bytes).unwrap();
    assert_eq!(loc.locale(), &LocaleId::parse("en-US").unwrap());

    let mix_bytes = archive
        .read_kind(MIX_ID.parse().unwrap(), NpakEntryKind::AudioMix)
        .unwrap();
    assert_eq!(&mix_bytes[..6], b"NAMX\x01\x00");
    AudioMixAsset::from_cooked(&mix_bytes).unwrap();

    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        LocalizationPlugin,
        DataTablePlugin,
        AudioPlugin::mock(),
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(archive.into()))
        .unwrap();
    let table_handle =
        load_asset_sync::<DataTableAsset>(app.world_mut().unwrap(), TABLE_ID.parse().unwrap())
            .unwrap();
    let loc_handle =
        load_asset_sync::<LocalizationCatalog>(app.world_mut().unwrap(), LOC_ID.parse().unwrap())
            .unwrap();
    let mix_handle =
        load_asset_sync::<AudioMixAsset>(app.world_mut().unwrap(), MIX_ID.parse().unwrap())
            .unwrap();
    assert!(
        app.world()
            .resource::<Assets<LocalizationCatalog>>()
            .get(loc_handle)
            .is_some()
    );
    assert!(
        app.world()
            .resource::<Assets<AudioMixAsset>>()
            .get(mix_handle)
            .is_some()
    );
    let table = app
        .world()
        .resource::<Assets<DataTableAsset>>()
        .get(table_handle)
        .unwrap();
    assert!(table.get(&TableKey::String("cell".into())).is_some());
    let deps = app
        .world()
        .resource::<AssetStates>()
        .state(table_handle.id())
        .unwrap()
        .dependencies();
    assert_eq!(deps, &[AssetProductRef::primary(ICON_ID.parse().unwrap())]);
}

#[test]
fn wave7_tileset_rules_mesh2d_nav2d_and_timeline_cook_and_pack_end_to_end() {
    use std::sync::Arc;

    use nara_animation::{
        AnimationPlugin,
        timeline::{TimelineAsset, TimelinePlugin},
    };
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetStates, Assets, RuntimeAssetSource, load_asset_sync,
        tilemap::{TileIndex, TileSetAsset, TileSetLoader, TileTerrainId},
    };
    use nara_core::Vec2;
    use nara_nav::{Nav2dPlugin, NavMesh2dAsset, NavMesh2dQuery, NavMeshDimension, NavQueryFilter};
    use nara_render_data::mesh2d::{Mesh2dAsset, Mesh2dLoader, Mesh2dSource};
    use nara_scene::{authoring::SceneEntity, spatial::Transform2d};

    const SCENE_ID: &str = "0193a100-7777-7000-8000-000000000001";
    const MESH2D_ID: &str = "0193a100-7777-7000-8000-000000000002";
    const ATLAS_ID: &str = "0193a100-7777-7000-8000-000000000003";
    const TILESET_ID: &str = "0193a100-7777-7000-8000-000000000004";
    const NAV2D_ID: &str = "0193a100-7777-7000-8000-000000000005";
    const TIMELINE_ID: &str = "0193a100-7777-7000-8000-000000000006";
    const SFX_ID: &str = "0193a100-7777-7000-8000-000000000007";
    const ENTITY_ID: &str = "0193a100-7777-7000-8000-000000000011";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir_all(&assets).unwrap();

    fs::write(
        assets.join("atlas.png"),
        include_bytes!("../../../../../reference-game/assets/power-cell.png"),
    )
    .unwrap();
    fs::write(
        assets.join("atlas.png.meta"),
        format!(r#"AssetMeta(id: "{ATLAS_ID}", importer: "nara.image", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("cue.wav"),
        include_bytes!("../../../../../examples/assets/pickup.wav"),
    )
    .unwrap();
    fs::write(
        assets.join("cue.wav.meta"),
        format!(r#"AssetMeta(id: "{SFX_ID}", importer: "nara.audio", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("ribbon.mesh2d.ron"),
        r#"Mesh2d(
    version: 1,
    vertices: [
        (position: (0.0, 0.0), uv: (0.0, 0.0), color: (1.0, 1.0, 1.0, 1.0)),
        (position: (2.0, 0.0), uv: (1.0, 0.0), color: (1.0, 1.0, 1.0, 1.0)),
        (position: (1.0, 2.0), uv: (0.5, 1.0), color: (1.0, 1.0, 1.0, 1.0)),
    ],
    indices: [0, 1, 2],
)"#,
    )
    .unwrap();
    fs::write(
        assets.join("ribbon.mesh2d.ron.meta"),
        format!(r#"AssetMeta(id: "{MESH2D_ID}", importer: "nara.mesh2d", settings: ())"#),
    )
    .unwrap();

    let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
    let mut ribbon = SceneEntity::new(ENTITY_ID.parse().unwrap(), "Ribbon");
    ribbon.set(&Transform2d::default()).unwrap();
    ribbon
        .set(&Mesh2dSource {
            mesh: AssetProductRef::primary(MESH2D_ID.parse().unwrap()),
            texture: Some(AssetProductRef::primary(ATLAS_ID.parse().unwrap())),
            tint: nara_core::Color::WHITE,
            alpha_mode: nara_render_data::AlphaMode2d::Blend,
            z_order: 0.0,
        })
        .unwrap();
    scene.entities.push(ribbon);
    let schemas = crate::schema::scene_schemas(&ComponentSchemaCatalog::default()).unwrap();
    fs::write(
        assets.join("arena.scene.ron"),
        scene.to_ron_with(&schemas).unwrap(),
    )
    .unwrap();
    fs::write(
        assets.join("arena.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE_ID}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("ground.tileset.ron"),
        format!(
            r#"TileSet(
    image: "{ATLAS_ID}",
    layout: TileAtlasLayout(tile_size: (16.0, 16.0), columns: 2, rows: 1),
    tiles: [(), (solid: true)],
    terrains: [(name: "grass", default_tile: (0))],
    rules: [
        (
            terrain: (0),
            priority: 10,
            neighbors: (n: Empty),
            candidates: [(tile: (1), weight: 1)],
        ),
    ],
)"#
        ),
    )
    .unwrap();
    fs::write(
        assets.join("ground.tileset.ron.meta"),
        format!(r#"AssetMeta(id: "{TILESET_ID}", importer: "nara.tileset", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("arena2d.nav.ron"),
        r#"(
    version: 1,
    two_d: Some((
        walkable: [[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)]],
        settings: (agent_radius: 0.25),
    )),
)"#,
    )
    .unwrap();
    fs::write(
        assets.join("arena2d.nav.ron.meta"),
        format!(r#"AssetMeta(id: "{NAV2D_ID}", importer: "nara.nav-mesh", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("intro.timeline.ron"),
        format!(
            r#"(
    version: 1,
    duration: 2.0,
    tracks: [
        Signal(name: "beat", markers: [(time_secs: 0.5, name: "start")]),
        AudioCue(markers: [
            (
                time_secs: 1.0,
                clip: "{SFX_ID}",
                bus: "sfx",
                volume: 0.8,
                pitch: 1.0,
                target: SelfEntity,
            ),
        ]),
    ],
)"#
        ),
    )
    .unwrap();
    fs::write(
        assets.join("intro.timeline.ron.meta"),
        format!(r#"AssetMeta(id: "{TIMELINE_ID}", importer: "nara.timeline", settings: ())"#),
    )
    .unwrap();

    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = \"Wave7Delivery\"\nversion = \"0.1.0\"\n[delivery]\nscenes = [\"{SCENE_ID}\"]\nassets = [\"{TILESET_ID}\", \"{NAV2D_ID}\", \"{TIMELINE_ID}\"]\n"
        ),
    )
    .unwrap();

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    // Scene pulls ribbon.mesh2d.ron + atlas.png; Timeline pulls cue.wav automatically.
    assert_eq!(report.assets, 7);

    let archive = NpakArchive::open(&report.archive).unwrap();
    let mesh_bytes = archive
        .read_kind(MESH2D_ID.parse().unwrap(), NpakEntryKind::Mesh2d)
        .unwrap();
    assert_eq!(&mesh_bytes[..8], b"NMS2\x01\x00\x00\x00");

    let tileset_bytes = archive
        .read_kind(TILESET_ID.parse().unwrap(), NpakEntryKind::TileSet)
        .unwrap();
    assert_eq!(&tileset_bytes[..6], b"NTLS\x01\x00");

    let nav_bytes = archive
        .read_kind(NAV2D_ID.parse().unwrap(), NpakEntryKind::NavMesh)
        .unwrap();
    assert_eq!(&nav_bytes[..4], b"NNAV");
    assert_eq!(
        nara_nav::validate_cooked_nav_mesh(&nav_bytes).unwrap(),
        NavMeshDimension::TwoD
    );

    let timeline_bytes = archive
        .read_kind(TIMELINE_ID.parse().unwrap(), NpakEntryKind::Timeline)
        .unwrap();
    assert_eq!(&timeline_bytes[..6], b"NTML\x01\x00");
    assert!(
        archive
            .read_kind(SFX_ID.parse().unwrap(), NpakEntryKind::Audio)
            .is_ok()
    );

    let mut app = App::new();
    app.add_plugins((
        nara_reflect::ComponentRegistryPlugin,
        AssetPlugin,
        AnimationPlugin,
        Nav2dPlugin,
        TimelinePlugin,
    ))
    .unwrap();
    app.register_asset_loader(Mesh2dLoader).unwrap();
    app.register_asset_loader(TileSetLoader).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(archive.into()))
        .unwrap();

    let world = app.world_mut().unwrap();
    let mesh_handle = load_asset_sync::<Mesh2dAsset>(world, MESH2D_ID.parse().unwrap()).unwrap();
    let tileset_handle =
        load_asset_sync::<TileSetAsset>(world, TILESET_ID.parse().unwrap()).unwrap();
    let nav_handle = load_asset_sync::<NavMesh2dAsset>(world, NAV2D_ID.parse().unwrap()).unwrap();
    let timeline_handle =
        load_asset_sync::<TimelineAsset>(world, TIMELINE_ID.parse().unwrap()).unwrap();

    let mesh = world
        .resource::<Assets<Mesh2dAsset>>()
        .get(mesh_handle)
        .unwrap();
    assert_eq!(mesh.vertices().len(), 3);
    assert_eq!(mesh.indices(), &[0, 1, 2]);

    let tileset = world
        .resource::<Assets<TileSetAsset>>()
        .get(tileset_handle)
        .unwrap();
    assert_eq!(tileset.terrains.len(), 1);
    assert_eq!(tileset.rules.len(), 1);
    assert_eq!(
        tileset.resolve_rule_tile(TileTerrainId(0), [None; 8], 0),
        Some(TileIndex(1))
    );

    let nav = world
        .resource::<Assets<NavMesh2dAsset>>()
        .get(nav_handle)
        .unwrap();
    let nav_query = NavMesh2dQuery::new(Arc::new(nav.clone())).unwrap();
    let path = nav_query
        .find_path(
            Vec2::new(1.0, 1.0),
            Vec2::new(9.0, 9.0),
            &NavQueryFilter::default(),
        )
        .unwrap();
    assert!(path.points().len() >= 2);

    let timeline = world
        .resource::<Assets<TimelineAsset>>()
        .get(timeline_handle)
        .unwrap();
    assert_eq!(timeline.duration(), 2.0);
    let timeline_deps = world
        .resource::<AssetStates>()
        .state(timeline_handle.id())
        .unwrap()
        .dependencies();
    assert_eq!(
        timeline_deps,
        &[AssetProductRef::primary(SFX_ID.parse().unwrap())]
    );
}
