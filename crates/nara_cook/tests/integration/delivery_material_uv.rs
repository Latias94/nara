use std::{fs, path::Path};

use nara_asset::{
    AlphaMode, AssetProductRef, BlendMode, ImportedBundle, ImportedProduct, ImporterRegistry,
    NpakEntryKind,
    convex_hull::{
        ConvexHull3d, ConvexHullSetAsset, convex_collision_kind, convex_collision_product,
    },
    cooked::{AssetBuildManifest, NpakArchive, SegmentId},
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    model::{
        CharacterRigAsset, CharacterRigSpecVersion, CharacterSkeletonBone, Indices,
        MToonDescriptor, MToonOutlineWidthMode, Material3dAsset, Material3dDescriptor, MeshAsset,
        MeshAttributes, MeshTopology, ModelAsset, ModelClipKind, ModelNode, ModelPrimitive,
        ModelTypedClip, ShadingModel3d, TextureBinding3d, TextureUvSet,
    },
};
use nara_cook::{
    delivery::{DeliveryError, DeliveryReport, cook_project_with_importers, default_importers},
    process::ProjectTrust,
    schema::builtin_subsystem_schemas,
};
use nara_core::{Affine3A, AssetId, EntityUuid, Vec2, Vec3};
use nara_pbr_shader::{
    MaterialLayoutTier, PsoAlphaMode, PsoManifest, PsoPassMask, stock_shader_digest,
};
use nara_reflect::{ComponentSchemaCatalog, Schema};
use nara_render_data_3d::{
    IrradianceProbe3d, LightCookie3d, LightmapAtlas3d, LodGroup3d, LodLevel3d, MultiMesh3d,
    MultiMeshLod3d,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    components::{Collider3dSource, Mesh3d, ModelScene3dSource, StandardMaterial},
    cook::cook_flattened_scene,
    cooked::CookedScene,
};

const SCENE: &str = "0193a100-1111-7000-8000-000000000401";
const MODEL: &str = "0193a100-1111-7000-8000-000000000402";
const GEOMETRY: &str = "0193a100-1111-7000-8000-000000000403";
const IMAGE: &str = "0193a100-1111-7000-8000-000000000404";

#[test]
fn cook_checks_multimesh_lod_kinds_and_includes_lod_only_products() {
    let project = project();
    let root = project.path();
    let mut importers = default_importers().unwrap();
    let base = primary(GEOMETRY);
    let [middle, far, wrong] = ["middle", "far", "raw"].map(|name| named(base, name));
    add_bundle(
        root,
        &mut importers,
        "mesh-lods",
        "1",
        ImportedBundle::new(
            mesh_product(base, false),
            vec![
                mesh_product(middle, false),
                mesh_product(far, false),
                ImportedProduct::new(wrong, NpakEntryKind::Raw, vec![0], vec![]),
            ],
        )
        .unwrap(),
    );
    let mut multi = MultiMesh3d::new(base, Default::default());
    multi.lods = [middle, far]
        .into_iter()
        .zip([10.0, 30.0])
        .map(|(mesh, min_distance)| MultiMeshLod3d {
            material: None,
            mesh: mesh.into(),
            min_distance,
            max_screen_fraction: None,
        })
        .collect();
    let write = |multi: &MultiMesh3d| {
        let mut row = row();
        row.set(multi).unwrap();
        write_scene(root, row);
    };
    write(&multi);
    let report = cook(root, importers.clone()).unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    let bytes = archive
        .read_product_kind(primary(SCENE), NpakEntryKind::Scene)
        .unwrap();
    let scene = CookedScene::parse(&bytes).unwrap();
    for mesh in [middle, far] {
        assert!(scene.asset_dependencies().contains(&mesh));
        archive
            .read_product_kind(mesh, NpakEntryKind::Mesh)
            .unwrap();
    }
    multi.lods[1].mesh = wrong.into();
    write(&multi);
    let error = cook(root, importers).unwrap_err();
    assert!(
        matches!(error, DeliveryError::WrongProductKind {
        owner, reference, expected: NpakEntryKind::Mesh, actual: NpakEntryKind::Raw,
    } if owner == primary(SCENE) && reference == wrong),
        "{error}"
    );
}

#[test]
fn detail_image_kinds_and_uv_sets_belong_to_each_draw() {
    use nara_render_data_3d::{DetailLayer3d, SurfaceMapping3d};

    let project = project();
    let root = project.path();
    let mut importers = default_importers().unwrap();
    let mesh = primary(GEOMETRY);
    let sibling = named(mesh, "no-uv");
    let material = named(mesh, "shared");
    let image = named(mesh, "image");
    let bytes = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    add_bundle(
        root,
        &mut importers,
        "detail",
        "1",
        ImportedBundle::new(
            mesh_product(mesh, true),
            vec![
                mesh_product(sibling, false),
                material_product(material, Material3dDescriptor::default()),
                ImportedProduct::new(image, NpakEntryKind::Image, bytes, vec![]),
            ],
        )
        .unwrap(),
    );
    let draw = |id, mesh| {
        let mut row = SceneEntity::new(entity(id), "Shared material");
        row.set(&Mesh3d::product(mesh)).unwrap();
        row.set(&StandardMaterial::product(material)).unwrap();
        row
    };
    let check = |mesh, layer: &DetailLayer3d| {
        let mut detailed = draw(0, mesh);
        detailed.set(layer).unwrap();
        write_rows(root, [detailed, draw(1, sibling)]);
        cook(root, importers.clone())
    };
    let mut layer = DetailLayer3d {
        albedo: Some(image.into()),
        mapping: SurfaceMapping3d::Uv1,
        ..Default::default()
    };
    let report = check(mesh, &layer).unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    let bytes = archive
        .read_product_kind(primary(SCENE), NpakEntryKind::Scene)
        .unwrap();
    assert!(
        CookedScene::parse(&bytes)
            .unwrap()
            .asset_dependencies()
            .contains(&image)
    );
    let missing = |layer: &DetailLayer3d, set| {
        let error = check(sibling, layer).unwrap_err();
        assert!(
            error.to_string().contains(&format!(
                "mesh {sibling} lacks UV set {set} required by DetailLayer3d"
            )),
            "{error}"
        );
    };
    missing(&layer, 1);
    layer.mapping = SurfaceMapping3d::Uv0;
    missing(&layer, 0);
    layer.mapping = SurfaceMapping3d::WorldTriplanar { sharpness: 4.0 };
    check(sibling, &layer).unwrap();
    layer.mask = Some(image.into());
    missing(&layer, 0);
    layer.strength = 0.0;
    check(sibling, &layer).unwrap();
    layer.strength = 1.0;
    layer.mask = None;
    layer.albedo = Some(mesh.into());
    let error = check(mesh, &layer).unwrap_err();
    assert!(
        matches!(error.root_error(), DeliveryError::WrongProductKind {
        owner, reference, expected: NpakEntryKind::Image, actual: NpakEntryKind::Mesh,
    } if *owner == primary(SCENE) && *reference == mesh),
        "{error}"
    );
}

#[test]
fn scene_draws_validate_direct_lod_and_model_override_uv_sets() {
    let project = project();
    let root = project.path();
    let mut importers = default_importers().unwrap();
    let model = primary(MODEL);
    let with_uv = named(model, "mesh-with-uv1");
    let without_uv = named(model, "mesh-without-uv1");
    let textured = named(model, "textured");
    let plain = named(model, "plain");
    let image = primary(IMAGE);
    let descriptor = Material3dDescriptor {
        height_texture: Some(TextureBinding3d {
            texture: image.into(),
            sampler: SamplerDescriptor::LINEAR_CLAMP,
            uv_set: TextureUvSet::Uv1,
            uv_transform: Default::default(),
        }),
        ..Default::default()
    };
    let image_bytes = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    add_bundle(
        root,
        &mut importers,
        "image",
        "1",
        ImportedBundle::primary_only(image.source_id(), NpakEntryKind::Image, image_bytes, vec![]),
    );
    let nodes = vec![node(1, &[with_uv, without_uv])];
    add_bundle(
        root,
        &mut importers,
        "model",
        "1",
        ImportedBundle::new(
            model_product(model, nodes),
            vec![
                mesh_product(with_uv, true),
                mesh_product(without_uv, false),
                material_product(textured, descriptor),
                material_product(plain, Material3dDescriptor::default()),
            ],
        )
        .unwrap(),
    );

    let check = |row, needs_uv1| {
        write_scene(root, row);
        let result = cook(root, importers.clone());
        if needs_uv1 {
            let error = result.unwrap_err();
            assert!(
                matches!(error, DeliveryError::Asset { id, ref message, .. }
                if id == primary(SCENE).source_id() && message.contains(&format!(
                    "mesh {without_uv} lacks UV set 1 required by material {textured}"
                ))),
                "{error}"
            );
        } else {
            result.unwrap();
        }
    };
    let draw = |mesh, material| {
        let mut row = row();
        row.set(&Mesh3d::product(mesh)).unwrap();
        row.set(&StandardMaterial::product(material)).unwrap();
        row
    };

    check(draw(without_uv, textured), true);
    check(draw(with_uv, textured), false);
    for (mesh, needs_uv1) in [(without_uv, true), (with_uv, false)] {
        let mut row = row();
        let mut multi = MultiMesh3d::new(mesh, Default::default());
        multi.material = Some(textured.into());
        row.set(&multi).unwrap();
        check(row, needs_uv1);
    }
    let mut multi = MultiMesh3d::new(with_uv, Default::default());
    multi.material = Some(textured.into());
    multi.lods.push(MultiMeshLod3d {
        material: None,
        mesh: without_uv.into(),
        min_distance: 8.0,
        max_screen_fraction: None,
    });
    let mut lod_row = row();
    lod_row.set(&multi).unwrap();
    check(lod_row, true);
    for (base, level, needs_uv1) in [(plain, textured, true), (textured, plain, false)] {
        multi.material = Some(base.into());
        multi.lods[0].material = Some(level.into());
        let mut lod_row = row();
        lod_row.set(&multi).unwrap();
        check(lod_row, needs_uv1);
    }
    multi.lods.clear();
    multi.shadow_proxy = Some(without_uv.into());
    let mut proxy_row = row();
    proxy_row.set(&multi).unwrap();
    check(proxy_row, true);
    for (base, level, needs_uv1) in [
        (textured, None, true),
        (plain, Some(textured), true),
        (textured, Some(plain), false),
    ] {
        let mut row = draw(with_uv, base);
        row.set(&LodGroup3d {
            levels: vec![LodLevel3d {
                mesh: without_uv.into(),
                material: level.map(Into::into),
                max_distance: None,
            }],
            ..Default::default()
        })
        .unwrap();
        check(row, needs_uv1);
    }
    for (material, needs_uv1) in [(textured, true), (plain, false)] {
        let mut row = row();
        row.set(&ModelScene3dSource {
            material: Some(material),
            ..model_source(model, "none")
        })
        .unwrap();
        check(row, needs_uv1);
    }
}

#[test]
fn delivery_checks_multimesh_and_light_cookie_product_kinds() {
    let project = project();
    let root = project.path();
    let mut importers = default_importers().unwrap();
    let wrong = primary(GEOMETRY);
    add_bundle(
        root,
        &mut importers,
        "wrong",
        "1",
        ImportedBundle::primary_only(wrong.source_id(), NpakEntryKind::Raw, vec![0], vec![]),
    );
    let valid_mesh = primary(MODEL);
    add_bundle(
        root,
        &mut importers,
        "valid",
        "1",
        ImportedBundle::new(mesh_product(valid_mesh, false), vec![]).unwrap(),
    );
    for expected in [
        NpakEntryKind::Mesh,
        NpakEntryKind::Material3d,
        NpakEntryKind::Image,
    ] {
        let mut row = row();
        match expected {
            NpakEntryKind::Mesh => row
                .set(&MultiMesh3d::new(wrong, Default::default()))
                .unwrap(),
            NpakEntryKind::Material3d => {
                let mut multi = MultiMesh3d::new(valid_mesh, Default::default());
                multi.material = Some(wrong.into());
                row.set(&multi).unwrap();
            }
            NpakEntryKind::Image => row.set(&LightCookie3d::from_asset(wrong)).unwrap(),
            _ => unreachable!(),
        }
        write_scene(root, row);
        let error = cook(root, importers.clone()).unwrap_err();
        assert!(
            matches!(error, DeliveryError::WrongProductKind {
            owner, reference, expected: required, actual: NpakEntryKind::Raw,
        } if owner == primary(SCENE) && reference == wrong && required == expected),
            "{error}"
        );
    }
}

#[test]
fn delivery_generates_distinct_stock_transmission_pso() {
    let project = project();
    let root = project.path();
    let mut importers = default_importers().unwrap();
    let mesh = primary(GEOMETRY);
    let glass = named(mesh, "glass");
    let opaque = named(mesh, "opaque");
    add_bundle(
        root,
        &mut importers,
        "mesh",
        "1",
        ImportedBundle::new(
            mesh_product(mesh, false),
            vec![
                material_product(
                    glass,
                    Material3dDescriptor {
                        transmission_factor: 0.75,
                        ..Default::default()
                    },
                ),
                material_product(opaque, Material3dDescriptor::default()),
            ],
        )
        .unwrap(),
    );
    let mut row = row();
    row.set(&Mesh3d::product(mesh)).unwrap();
    row.set(&StandardMaterial::product(glass)).unwrap();
    let mut multi = MultiMesh3d::new(mesh, Default::default());
    multi.material = Some(opaque.into());
    row.set(&multi).unwrap();
    write_scene(root, row);
    let report = cook(root, importers).unwrap();
    let manifest =
        PsoManifest::from_cooked(&fs::read(report.pso_manifest_cooked.unwrap()).unwrap()).unwrap();
    let [opaque, glass] = manifest.entries() else {
        panic!("expected two stock PSOs: {:?}", manifest.entries());
    };
    assert_eq!((opaque.custom_shader, glass.custom_shader), (None, None));
    assert!(!opaque.uses_scene_color && glass.uses_scene_color);
    assert!(opaque.passes.contains(PsoPassMask::DEPTH));
    assert!(!glass.passes.contains(PsoPassMask::DEPTH));
}

#[test]
fn delivery_checks_convex_hull_references_and_includes_them_in_boot() {
    let project = project();
    let root = project.path();
    let model = primary(MODEL);
    let mesh = primary(GEOMETRY);
    let second = named(mesh, "second-mesh");
    let extra_primitive = named(mesh, "extra-primitive");
    let first_hull = convex_collision_product(mesh);
    let hull = convex_collision_product(second);
    let kind = convex_collision_kind();
    let nodes = vec![
        node(1, &[]),
        node(2, &[mesh, extra_primitive]),
        node(3, &[mesh]),
        node(4, &[second]),
    ];
    let geometry = vec![
        mesh_product(second, false),
        mesh_product(extra_primitive, false),
        ImportedProduct::new(first_hull, kind, tetrahedron(), vec![]),
    ];
    for (version, product) in [
        ("missing", None),
        ("wrong_kind", Some((NpakEntryKind::Raw, tetrahedron()))),
        ("invalid_ncvx", Some((kind, b"NCVX\x01\x00\x01".to_vec()))),
        ("valid", Some((kind, tetrahedron()))),
    ] {
        let mut importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut importers,
            "model",
            "1",
            ImportedBundle::new(model_product(model, nodes.clone()), vec![]).unwrap(),
        );
        let mut products = geometry.clone();
        if let Some((kind, bytes)) = product {
            products.push(ImportedProduct::new(hull, kind, bytes, vec![]));
        }
        add_bundle(
            root,
            &mut importers,
            "geometry",
            version,
            ImportedBundle::new(mesh_product(mesh, false), products).unwrap(),
        );
        for via_model in [false, true] {
            let mut row = row();
            if via_model {
                row.set(&model_source(model, "convex_hull_set")).unwrap();
            } else {
                row.set(&Collider3dSource {
                    shape: "convex_hull_set".into(),
                    mesh: Some(hull),
                    ..Default::default()
                })
                .unwrap();
            }
            write_scene(root, row);
            let result = cook(root, importers.clone());
            if version == "valid" {
                let manifest_path = result.unwrap().segmented.unwrap().manifest;
                let manifest =
                    AssetBuildManifest::decode(&fs::read(manifest_path).unwrap()).unwrap();
                assert_eq!(manifest.index()[&hull].kind, kind);
                assert_eq!(manifest.index()[&hull].segment, SegmentId::BOOT);
                if via_model {
                    assert_eq!(manifest.index()[&first_hull].segment, SegmentId::BOOT);
                }
            } else {
                let error = result.unwrap_err();
                let owner = primary(SCENE);
                let correct_error = match version {
                    "missing" => matches!(error.root_error(), DeliveryError::MissingProduct {
                        owner: Some(requested_by), reference, ..
                    } if *requested_by == owner && *reference == hull),
                    "wrong_kind" => matches!(error.root_error(), DeliveryError::WrongProductKind {
                        owner: requested_by, reference, expected, actual: NpakEntryKind::Raw
                    } if *requested_by == owner && *reference == hull && *expected == kind),
                    _ => matches!(error.root_error(), DeliveryError::Asset { id, message, .. }
                        if *id == mesh.source_id() && message.contains(&format!("convex collision product {hull}"))),
                };
                assert!(correct_error, "{version}, via_model={via_model}: {error}");
            }
        }
    }
}

#[test]
fn delivery_validates_cooked_baked_lighting_columns() {
    assert_baked_column_validation(&LightmapAtlas3d::default());
    assert_baked_column_validation(&IrradianceProbe3d::default());
}

fn assert_baked_column_validation<T: Schema>(component: &T) {
    let project = project();
    let root = project.path();
    let mut row = row();
    row.set(component).unwrap();
    let mut document = SceneDocument::new(SCENE.parse().unwrap());
    document.entities.push(row);
    let schema = T::type_schema().unwrap();
    let payload = component.encode_postcard().unwrap();
    let catalog = ComponentSchemaCatalog::from_components([schema]).unwrap();
    let bytes = cook_flattened_scene(&document, &catalog).unwrap().bytes;
    let mut corrupt = bytes.clone();
    // Change only the component payload to preserve NSCN framing and the native schema hash.
    let mut offsets = corrupt
        .windows(payload.len())
        .enumerate()
        .filter_map(|(offset, data)| (data == payload).then_some(offset));
    let offset = offsets.next().unwrap();
    assert!(offsets.next().is_none());
    corrupt[offset..offset + payload.len()].fill(0xff);
    CookedScene::parse(&corrupt).unwrap();
    let scene = primary(SCENE);
    let cook_bytes = |bytes, version| {
        let mut importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut importers,
            "baked",
            version,
            ImportedBundle::primary_only(scene.source_id(), NpakEntryKind::Scene, bytes, vec![]),
        );
        cook(root, importers)
    };
    cook_bytes(bytes, "valid").unwrap();
    let error = cook_bytes(corrupt, "corrupt").unwrap_err();
    assert!(
        matches!(error, DeliveryError::Asset { id, ref message, .. }
            if id == scene.source_id() && message.contains(&format!("could not decode cooked component '{}'", T::COMPONENT_ID))),
        "{error}"
    );
}

fn project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname='Delivery fixture'\nversion='0.1.0'\n[delivery]\nscenes=['{SCENE}']\n"
        ),
    )
    .unwrap();
    project
}

fn primary(id: &str) -> AssetProductRef {
    AssetProductRef::primary(id.parse().unwrap())
}

fn named(source: AssetProductRef, name: &str) -> AssetProductRef {
    AssetProductRef::named(source.source_id(), name).unwrap()
}

fn entity(index: u8) -> EntityUuid {
    format!("0193a100-1111-7000-8000-0000000005{index:02x}")
        .parse()
        .unwrap()
}

fn row() -> SceneEntity {
    SceneEntity::new(entity(0), "Test entity")
}

fn node(index: u8, meshes: &[AssetProductRef]) -> ModelNode {
    ModelNode {
        id: entity(index),
        name: format!("Node {index}"),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: meshes
            .iter()
            .map(|&mesh| ModelPrimitive {
                mesh,
                material: None,
            })
            .collect(),
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    }
}

fn model_product(reference: AssetProductRef, nodes: Vec<ModelNode>) -> ImportedProduct {
    let bytes = ModelAsset::new(nodes).unwrap().encode_cooked().unwrap();
    ImportedProduct::new(reference, NpakEntryKind::Model, bytes, vec![])
}

fn model_source(model: AssetProductRef, collider: &str) -> ModelScene3dSource {
    ModelScene3dSource {
        model,
        material: None,
        enable_cameras: false,
        enable_shadows: false,
        animation_root: None,
        collider: collider.into(),
    }
}

fn mesh_product(reference: AssetProductRef, has_uv1: bool) -> ImportedProduct {
    let bytes = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0u32, 1, 2],
        MeshAttributes {
            tex_coords_1: has_uv1.then(|| vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            ..Default::default()
        },
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    ImportedProduct::new(reference, NpakEntryKind::Mesh, bytes, vec![])
}

fn material_product(
    reference: AssetProductRef,
    descriptor: Material3dDescriptor,
) -> ImportedProduct {
    let bytes = Material3dAsset::new(descriptor)
        .unwrap()
        .encode_cooked()
        .unwrap();
    ImportedProduct::new(reference, NpakEntryKind::Material3d, bytes, vec![])
}

fn tetrahedron() -> Vec<u8> {
    let hull = ConvexHull3d::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z],
        vec![0, 2, 1, 0, 1, 3, 0, 3, 2, 1, 2, 3],
    )
    .unwrap();
    ConvexHullSetAsset::new(vec![hull]).unwrap().encode_cooked()
}

fn add_bundle(
    root: &Path,
    importers: &mut ImporterRegistry,
    name: &str,
    version: &str,
    bundle: ImportedBundle,
) {
    let importer = format!("fixture.{name}");
    write_asset(
        root,
        &format!("{name}.fixture"),
        bundle.source_id(),
        &importer,
        "fixture",
    );
    importers
        .register_path_independent_adapter(importer, version, move |_, _| Ok(bundle.clone()))
        .unwrap();
}

fn write_scene(root: &Path, row: SceneEntity) {
    write_rows(root, [row]);
}

fn write_rows(root: &Path, rows: impl IntoIterator<Item = SceneEntity>) {
    let mut document = SceneDocument::new(SCENE.parse().unwrap());
    document.entities.extend(rows);
    let text = document
        .to_ron_with(&builtin_subsystem_schemas().unwrap())
        .unwrap();
    write_asset(
        root,
        "test.scene.ron",
        primary(SCENE).source_id(),
        "nara.scene",
        &text,
    );
}

fn write_asset(root: &Path, name: &str, id: AssetId, importer: &str, source: &str) {
    let assets = root.join("assets");
    fs::write(assets.join(name), source).unwrap();
    fs::write(
        assets.join(format!("{name}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )
    .unwrap();
}

fn cook(root: &Path, importers: ImporterRegistry) -> Result<DeliveryReport, DeliveryError> {
    cook_project_with_importers(root, ProjectTrust::Untrusted, importers, || false, |_| {})
}

#[test]
fn cook_includes_proxy_only_mesh_and_rejects_non_mesh_proxy() {
    let project = project();
    let root = project.path();
    let mut importers = default_importers().unwrap();
    let base = primary(GEOMETRY);
    let proxy = named(base, "shadow-only");
    let wrong = named(base, "raw");
    add_bundle(
        root,
        &mut importers,
        "proxy",
        "1",
        ImportedBundle::new(
            mesh_product(base, false),
            vec![
                mesh_product(proxy, false),
                ImportedProduct::new(wrong, NpakEntryKind::Raw, vec![0], vec![]),
            ],
        )
        .unwrap(),
    );
    let write = |reference: AssetProductRef| {
        let mut entity = row();
        entity
            .set(&MultiMesh3d::new(base, Default::default()).with_shadow_proxy(reference))
            .unwrap();
        write_scene(root, entity);
    };
    write(proxy);
    let report = cook(root, importers.clone()).unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    let bytes = archive
        .read_product_kind(primary(SCENE), NpakEntryKind::Scene)
        .unwrap();
    assert!(
        CookedScene::parse(&bytes)
            .unwrap()
            .asset_dependencies()
            .contains(&proxy)
    );
    archive
        .read_product_kind(proxy, NpakEntryKind::Mesh)
        .unwrap();
    write(wrong);
    let error = cook(root, importers).unwrap_err();
    assert!(
        matches!(error, DeliveryError::WrongProductKind {
        owner, reference, expected: NpakEntryKind::Mesh, actual: NpakEntryKind::Raw,
    } if owner == primary(SCENE) && reference == wrong),
        "{error}"
    );
}

fn mesh_product_with_uvs(
    reference: AssetProductRef,
    has_uv0: bool,
    has_uv1: bool,
    topology: MeshTopology,
) -> ImportedProduct {
    let indices = match topology {
        MeshTopology::TriangleList => vec![0u32, 1, 2],
        MeshTopology::LineList => vec![0u32, 1],
        _ => unreachable!(),
    };
    let bytes = MeshAsset::from_streams(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        Indices::U32(indices),
        MeshAttributes {
            tex_coords_0: has_uv0.then(|| vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            tex_coords_1: has_uv1.then(|| vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            ..Default::default()
        },
        topology,
        Vec::new(),
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    ImportedProduct::new(reference, NpakEntryKind::Mesh, bytes, vec![])
}

#[test]
fn delivery_generates_mtoon_pso_manifest_and_outline_pass() {
    let project = project();
    let root = project.path();
    let mut importers = default_importers().unwrap();
    let tri_mesh = primary(GEOMETRY);
    let line_mesh = named(tri_mesh, "line");
    let mtoon_outlined = named(tri_mesh, "mtoon-outlined");
    let mtoon_plain = named(tri_mesh, "mtoon-plain");
    let mtoon_blend_zwrite = named(tri_mesh, "mtoon-blend-zwrite");
    add_bundle(
        root,
        &mut importers,
        "mtoon-pso",
        "1",
        ImportedBundle::new(
            mesh_product_with_uvs(tri_mesh, true, false, MeshTopology::TriangleList),
            vec![
                mesh_product_with_uvs(line_mesh, true, false, MeshTopology::LineList),
                material_product(
                    mtoon_outlined,
                    Material3dDescriptor {
                        shading_model: ShadingModel3d::MToon,
                        mtoon: Some(Box::new(MToonDescriptor {
                            outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                            outline_width_factor: 0.02,
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                ),
                material_product(
                    mtoon_plain,
                    Material3dDescriptor {
                        shading_model: ShadingModel3d::MToon,
                        double_sided: true,
                        mtoon: Some(Box::new(MToonDescriptor {
                            outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                            outline_width_factor: 0.0,
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                ),
                material_product(
                    mtoon_blend_zwrite,
                    Material3dDescriptor {
                        shading_model: ShadingModel3d::MToon,
                        alpha_mode: AlphaMode::Blend(BlendMode::Straight),
                        mtoon: Some(Box::new(MToonDescriptor {
                            transparent_with_z_write: true,
                            outline_width_mode: MToonOutlineWidthMode::ScreenCoordinates,
                            outline_width_factor: 0.01,
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                ),
            ],
        )
        .unwrap(),
    );

    let draw = |id, mesh, material| {
        let mut entity = SceneEntity::new(entity(id), "MToon Draw");
        entity.set(&Mesh3d::product(mesh)).unwrap();
        entity.set(&StandardMaterial::product(material)).unwrap();
        entity
    };
    write_rows(
        root,
        [
            draw(0, tri_mesh, mtoon_outlined),
            draw(1, tri_mesh, mtoon_plain),
            draw(2, tri_mesh, mtoon_blend_zwrite),
            draw(3, line_mesh, mtoon_outlined),
        ],
    );
    let report = cook(root, importers).unwrap();
    let manifest =
        PsoManifest::from_cooked(&fs::read(report.pso_manifest_cooked.unwrap()).unwrap()).unwrap();
    let mtoon_digest = Some(stock_shader_digest(MaterialLayoutTier::MToon));
    let base_color = PsoPassMask::MESH | PsoPassMask::OUTLINE | PsoPassMask::WIREFRAME;

    let find = |alpha, topology, double_sided| {
        manifest
            .entries()
            .iter()
            .find(|entry| {
                entry.tier == MaterialLayoutTier::MToon
                    && entry.alpha == alpha
                    && entry.topology == topology
                    && entry.double_sided == double_sided
            })
            .copied()
            .unwrap_or_else(|| {
                panic!(
                    "missing MToon PSO ({alpha:?}, {topology:?}, double_sided={double_sided}) in {:?}",
                    manifest.entries()
                )
            })
    };

    let opaque_outlined = find(PsoAlphaMode::Opaque, MeshTopology::TriangleList, false);
    assert_eq!(opaque_outlined.shader_digest, mtoon_digest);
    assert_eq!(opaque_outlined.custom_shader, None);
    assert_eq!(
        opaque_outlined.passes,
        base_color | PsoPassMask::DEPTH | PsoPassMask::SHADOW | PsoPassMask::MTOON_OUTLINE
    );

    let opaque_plain = find(PsoAlphaMode::Opaque, MeshTopology::TriangleList, true);
    assert_eq!(opaque_plain.shader_digest, mtoon_digest);
    assert_eq!(
        opaque_plain.passes,
        base_color | PsoPassMask::DEPTH | PsoPassMask::SHADOW
    );
    assert!(!opaque_plain.passes.contains(PsoPassMask::MTOON_OUTLINE));

    let blend_zwrite = find(
        PsoAlphaMode::Blend(BlendMode::Straight),
        MeshTopology::TriangleList,
        false,
    );
    assert_eq!(blend_zwrite.shader_digest, mtoon_digest);
    assert_eq!(blend_zwrite.passes, base_color | PsoPassMask::MTOON_OUTLINE);
    assert!(!blend_zwrite.passes.contains(PsoPassMask::DEPTH));
    assert!(!blend_zwrite.passes.contains(PsoPassMask::SHADOW));

    let line_outlined = find(PsoAlphaMode::Opaque, MeshTopology::LineList, false);
    assert_eq!(line_outlined.shader_digest, mtoon_digest);
    assert_eq!(line_outlined.passes, base_color | PsoPassMask::DEPTH);
    assert!(!line_outlined.passes.contains(PsoPassMask::MTOON_OUTLINE));
}

#[test]
fn mtoon_uv_validation_enforces_mesh_uv_slots_and_exempts_matcap() {
    let project = project();
    let root = project.path();
    let mut importers = default_importers().unwrap();
    let mesh_uv0_only = primary(GEOMETRY);
    let mesh_uv0_uv1 = named(mesh_uv0_only, "uv0-uv1");
    let matcap_only_uv1 = named(mesh_uv0_only, "mtoon-matcap");
    let shade_uv1 = named(mesh_uv0_only, "mtoon-shade-uv1");
    let outline_uv1 = named(mesh_uv0_only, "mtoon-outline-uv1");
    let image = primary(IMAGE);
    let image_bytes = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 4],
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    add_bundle(
        root,
        &mut importers,
        "mtoon-image",
        "1",
        ImportedBundle::primary_only(image.source_id(), NpakEntryKind::Image, image_bytes, vec![]),
    );
    let binding = |uv_set| TextureBinding3d {
        texture: image.into(),
        sampler: SamplerDescriptor::LINEAR_CLAMP,
        uv_set,
        uv_transform: Default::default(),
    };
    add_bundle(
        root,
        &mut importers,
        "mtoon-uv",
        "1",
        ImportedBundle::new(
            mesh_product_with_uvs(mesh_uv0_only, true, false, MeshTopology::TriangleList),
            vec![
                mesh_product_with_uvs(mesh_uv0_uv1, true, true, MeshTopology::TriangleList),
                material_product(
                    matcap_only_uv1,
                    Material3dDescriptor {
                        shading_model: ShadingModel3d::MToon,
                        base_color_texture: Some(binding(TextureUvSet::Uv0)),
                        mtoon: Some(Box::new(MToonDescriptor {
                            // MatCap samples view-space normals, never mesh UV1.
                            matcap_texture: Some(binding(TextureUvSet::Uv1)),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                ),
                material_product(
                    shade_uv1,
                    Material3dDescriptor {
                        shading_model: ShadingModel3d::MToon,
                        mtoon: Some(Box::new(MToonDescriptor {
                            shade_color_texture: Some(binding(TextureUvSet::Uv1)),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                ),
                material_product(
                    outline_uv1,
                    Material3dDescriptor {
                        shading_model: ShadingModel3d::MToon,
                        mtoon: Some(Box::new(MToonDescriptor {
                            outline_width_texture: Some(binding(TextureUvSet::Uv1)),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                ),
            ],
        )
        .unwrap(),
    );

    let check = |mesh, material| {
        let mut draw = row();
        draw.set(&Mesh3d::product(mesh)).unwrap();
        draw.set(&StandardMaterial::product(material)).unwrap();
        write_scene(root, draw);
        cook(root, importers.clone())
    };

    // View-space MatCap does not require TEXCOORD_1 on a UV0-only mesh.
    check(mesh_uv0_only, matcap_only_uv1).unwrap();

    // Mesh-UV MToon slots enforce TEXCOORD_1 via required_uv_sets().
    for material in [shade_uv1, outline_uv1] {
        let error = check(mesh_uv0_only, material).unwrap_err();
        assert!(
            matches!(error, DeliveryError::Asset { id, ref message, .. }
            if id == primary(SCENE).source_id()
                && message.contains(&format!(
                    "mesh {mesh_uv0_only} lacks UV set 1 required by material {material}"
                ))),
            "{error}"
        );
        check(mesh_uv0_uv1, material).unwrap();
    }
}

#[test]
fn cook_validates_skeletal_clip_pose_database_and_character_rig_products() {
    let valid_rig = CharacterRigAsset {
        spec_version: CharacterRigSpecVersion::Vrm1,
        skeleton: vec![CharacterSkeletonBone {
            bone_index: 0,
            node_index: 0,
            entity_id: entity(1),
            name: "hips".into(),
            parent_bone: None,
        }],
        humanoid_bones: std::collections::BTreeMap::from([("hips".into(), 0)]),
        spring_bone: None,
        node_constraints: Vec::new(),
        look_at: None,
        expressions: None,
    }
    .encode_cooked()
    .unwrap();

    #[cfg(feature = "baozi-importer")]
    let (valid_clip, valid_db, db_hot_clip) = {
        use nara_asset::{AssetMeta, AssetSourcePath, ImportContext};

        let glb = include_bytes!("../fixtures/baozi_extended/RiggedSimple/RiggedSimple.glb");
        let meta = AssetMeta::from_ron(format!(
            r#"AssetMeta(id: "{MODEL}", importer: "nara.baozi", settings: ())"#
        ))
        .unwrap();
        let path = AssetSourcePath::new("assets/rigged.glb").unwrap();
        let ctx = ImportContext::new(&meta, "test").with_source_path(&path);
        let imported = nara_import_baozi::import_with_report(glb, &ctx).unwrap();
        let clip_ref = imported
            .animations
            .iter()
            .find_map(|anim| anim.skeletal_clip)
            .expect("RiggedSimple should emit a PCLIP skeletal clip");
        let clip_bytes = imported.bundle.get(clip_ref).unwrap().bytes.clone();
        let pose_db = nara_import_baozi::cook_pose_database(glb, &ctx, None).unwrap();
        let hot_bytes = pose_db.hot_clip_products[0].bytes.clone();
        (clip_bytes, pose_db.database_product.bytes, hot_bytes)
    };

    let project = project();
    let root = project.path();
    let model = primary(MODEL);
    let rig_ref = named(model, "rig");
    let clip_ref = named(model, "clip");
    let db_ref = named(model, "pose-db");
    let hot_clip_ref = named(model, "pose-db-hot-0");

    let build_bundle =
        |rig_bytes: Vec<u8>, clip_bytes: Option<Vec<u8>>, db_bytes: Option<(Vec<u8>, Vec<u8>)>| {
            let mut model_asset = ModelAsset::new(vec![node(1, &[])])
                .unwrap()
                .with_character_rig(rig_ref)
                .unwrap();
            let mut typed = Vec::new();
            let mut subproducts = vec![ImportedProduct::new(
                rig_ref,
                NpakEntryKind::CharacterRig,
                rig_bytes,
                vec![],
            )];
            if let Some(bytes) = clip_bytes {
                typed.push(ModelTypedClip {
                    product: clip_ref,
                    kind: ModelClipKind::SkeletalClip,
                });
                subproducts.push(ImportedProduct::new(
                    clip_ref,
                    NpakEntryKind::SkeletalClip,
                    bytes,
                    vec![],
                ));
            }
            if let Some((db, hot)) = db_bytes {
                typed.push(ModelTypedClip {
                    product: db_ref,
                    kind: ModelClipKind::PoseDatabase,
                });
                subproducts.push(ImportedProduct::new(
                    db_ref,
                    NpakEntryKind::PoseDatabase,
                    db,
                    vec![hot_clip_ref],
                ));
                subproducts.push(ImportedProduct::new(
                    hot_clip_ref,
                    NpakEntryKind::SkeletalClip,
                    hot,
                    vec![],
                ));
            }
            if !typed.is_empty() {
                model_asset = model_asset.with_typed_clips(typed).unwrap();
            }
            let primary_product = ImportedProduct::new(
                model,
                NpakEntryKind::Model,
                model_asset.encode_cooked().unwrap(),
                model_asset.dependencies().map(|(r, _)| r).collect(),
            );
            ImportedBundle::new(primary_product, subproducts).unwrap()
        };

    let mut scene_row = row();
    scene_row.set(&model_source(model, "none")).unwrap();
    write_scene(root, scene_row);

    // 1. Valid products cook into NPAK and validate cleanly.
    let mut importers = default_importers().unwrap();
    #[cfg(feature = "baozi-importer")]
    let valid_bundle = build_bundle(
        valid_rig.clone(),
        Some(valid_clip.clone()),
        Some((valid_db.clone(), db_hot_clip.clone())),
    );
    #[cfg(not(feature = "baozi-importer"))]
    let valid_bundle = build_bundle(valid_rig.clone(), None, None);

    add_bundle(root, &mut importers, "character", "valid", valid_bundle);
    let report = cook(root, importers.clone()).unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    let decoded_rig = CharacterRigAsset::from_cooked(
        &archive
            .read_product_kind(rig_ref, NpakEntryKind::CharacterRig)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(decoded_rig.skeleton.len(), 1);

    #[cfg(feature = "baozi-importer")]
    {
        let cooked_clip = archive
            .read_product_kind(clip_ref, NpakEntryKind::SkeletalClip)
            .unwrap();
        nara_animation::SkeletalClipAsset::validate_bytes(&cooked_clip).unwrap();

        let cooked_db = archive
            .read_product_kind(db_ref, NpakEntryKind::PoseDatabase)
            .unwrap();
        nara_animation::PoseDatabaseAsset::validate_bytes(&cooked_db).unwrap();

        let cooked_hot = archive
            .read_product_kind(hot_clip_ref, NpakEntryKind::SkeletalClip)
            .unwrap();
        nara_animation::SkeletalClipAsset::validate_bytes(&cooked_hot).unwrap();
    }
    drop(archive);

    // 2. Corrupt CharacterRig is rejected before publication.
    let mut corrupt_importers = default_importers().unwrap();
    add_bundle(
        root,
        &mut corrupt_importers,
        "character",
        "bad-rig",
        build_bundle(b"NCHR\x00\x00".to_vec(), None, None),
    );
    let error = cook(root, corrupt_importers).unwrap_err();
    assert!(
        matches!(error.root_error(), DeliveryError::Asset { id, .. } if *id == model.source_id()),
        "expected NCHR validation failure, got {error}"
    );

    // 3. Corrupt SkeletalClip and PoseDatabase are rejected by zero-copy validation.
    #[cfg(feature = "baozi-importer")]
    {
        let mut bad_clip_importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut bad_clip_importers,
            "character",
            "bad-clip",
            build_bundle(valid_rig.clone(), Some(b"PCLIP_BAD".to_vec()), None),
        );
        let error = cook(root, bad_clip_importers).unwrap_err();
        assert!(
            matches!(error.root_error(), DeliveryError::Asset { id, .. } if *id == model.source_id()),
            "expected PCLIP validation failure, got {error}"
        );

        let mut bad_db_importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut bad_db_importers,
            "character",
            "bad-db",
            build_bundle(
                valid_rig,
                Some(valid_clip),
                Some((b"PDB0_BAD".to_vec(), db_hot_clip)),
            ),
        );
        let error = cook(root, bad_db_importers).unwrap_err();
        assert!(
            matches!(error.root_error(), DeliveryError::Asset { id, .. } if *id == model.source_id()),
            "expected PDB0 validation failure, got {error}"
        );
    }
}

#[test]
fn cook_validates_pose_database_hot_clips_character_rig_model_match_and_primitive_lods() {
    use nara_asset::model::ModelPrimitiveLod;

    let project = project();
    let root = project.path();
    let model = primary(MODEL);
    let rig_ref = named(model, "rig");
    let lod0 = named(model, "lod0-uv1");
    let lod1_no_uv1 = named(model, "lod1-no-uv1");
    let lod1_uv1 = named(model, "lod1-uv1");
    let lod1_wrong_kind = named(model, "lod1-raw");
    let mtoon_uv1 = named(model, "mtoon-shade-uv1");
    let plain_mat = named(model, "plain-mat");
    let image = primary(IMAGE);
    let image_bytes = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 4],
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    let mtoon_desc = Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        mtoon: Some(Box::new(MToonDescriptor {
            shade_color_texture: Some(TextureBinding3d {
                texture: image.into(),
                sampler: SamplerDescriptor::LINEAR_CLAMP,
                uv_set: TextureUvSet::Uv1,
                uv_transform: Default::default(),
            }),
            ..Default::default()
        })),
        ..Default::default()
    };

    let make_lod_mesh = |reference: AssetProductRef, has_uv1: bool, triangles: usize| {
        let mut vertices = Vec::with_capacity(triangles * 3);
        let mut indices = Vec::with_capacity(triangles * 3);
        let mut uv0 = Vec::with_capacity(triangles * 3);
        let mut uv1 = Vec::with_capacity(triangles * 3);
        for t in 0..triangles {
            let base = (t * 3) as u32;
            let x = t as f32;
            vertices.extend([
                Vec3::new(x, 0.0, 0.0),
                Vec3::new(x + 1.0, 0.0, 0.0),
                Vec3::new(x, 1.0, 0.0),
            ]);
            indices.extend([base, base + 1, base + 2]);
            uv0.extend([Vec2::ZERO, Vec2::X, Vec2::Y]);
            uv1.extend([Vec2::ZERO, Vec2::X, Vec2::Y]);
        }
        let bytes = MeshAsset::from_streams(
            vertices,
            Indices::U32(indices),
            MeshAttributes {
                tex_coords_0: Some(uv0),
                tex_coords_1: has_uv1.then_some(uv1),
                ..Default::default()
            },
            MeshTopology::TriangleList,
            Vec::new(),
        )
        .unwrap()
        .encode_cooked()
        .unwrap();
        ImportedProduct::new(reference, NpakEntryKind::Mesh, bytes, vec![])
    };

    let write_model_scene = |override_mat: Option<AssetProductRef>| {
        let mut scene_row = row();
        let mut src = model_source(model, "none");
        src.material = override_mat;
        scene_row.set(&src).unwrap();
        write_scene(root, scene_row);
    };

    // 1. P2-3: LOD0 has UV1 for MToon shade_color_texture, embedded primitive LOD1 lacks UV1 -> rejected.
    {
        let mut importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut importers,
            "img",
            "1",
            ImportedBundle::primary_only(
                image.source_id(),
                NpakEntryKind::Image,
                image_bytes.clone(),
                vec![],
            ),
        );
        let model_asset = ModelAsset::new(vec![ModelNode {
            id: entity(1),
            name: "MeshNode".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            primitives: vec![ModelPrimitive {
                mesh: lod0,
                material: Some(mtoon_uv1),
            }],
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        }])
        .unwrap()
        .with_primitive_lods(vec![vec![
            ModelPrimitiveLod {
                mesh: lod0,
                triangle_count: 2,
                geometric_error: 0.0,
                max_distance: Some(10.0),
                bounds: None,
            },
            ModelPrimitiveLod {
                mesh: lod1_no_uv1,
                triangle_count: 1,
                geometric_error: 0.1,
                max_distance: None,
                bounds: None,
            },
        ]])
        .unwrap();
        let primary_prod = ImportedProduct::new(
            model,
            NpakEntryKind::Model,
            model_asset.encode_cooked().unwrap(),
            model_asset.dependencies().map(|(r, _)| r).collect(),
        );
        add_bundle(
            root,
            &mut importers,
            "model",
            "lod-bad-uv",
            ImportedBundle::new(
                primary_prod,
                vec![
                    make_lod_mesh(lod0, true, 2),
                    make_lod_mesh(lod1_no_uv1, false, 1),
                    material_product(mtoon_uv1, mtoon_desc.clone()),
                ],
            )
            .unwrap(),
        );
        write_model_scene(None);
        let error = cook(root, importers).unwrap_err();
        assert!(
            error.to_string().contains(&format!(
                "mesh {lod1_no_uv1} lacks UV set 1 required by material {mtoon_uv1}"
            )),
            "expected LOD1 UV1 rejection, got: {error}"
        );
    }

    // 2. P2-3: Embedded LOD1 with wrong product kind rejected; override material UV1 rejected;
    // valid LOD1 with UV1 succeeds while staying out of model.dependencies() (lazy loading intact).
    {
        let mut importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut importers,
            "img",
            "2",
            ImportedBundle::primary_only(
                image.source_id(),
                NpakEntryKind::Image,
                image_bytes.clone(),
                vec![],
            ),
        );
        let bad_kind_model = ModelAsset::new(vec![ModelNode {
            id: entity(1),
            name: "MeshNode".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            primitives: vec![ModelPrimitive {
                mesh: lod0,
                material: Some(plain_mat),
            }],
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        }])
        .unwrap()
        .with_primitive_lods(vec![vec![
            ModelPrimitiveLod {
                mesh: lod0,
                triangle_count: 2,
                geometric_error: 0.0,
                max_distance: Some(10.0),
                bounds: None,
            },
            ModelPrimitiveLod {
                mesh: lod1_wrong_kind,
                triangle_count: 1,
                geometric_error: 0.1,
                max_distance: None,
                bounds: None,
            },
        ]])
        .unwrap();
        add_bundle(
            root,
            &mut importers,
            "model",
            "lod-bad-kind",
            ImportedBundle::new(
                ImportedProduct::new(
                    model,
                    NpakEntryKind::Model,
                    bad_kind_model.encode_cooked().unwrap(),
                    bad_kind_model.dependencies().map(|(r, _)| r).collect(),
                ),
                vec![
                    make_lod_mesh(lod0, true, 2),
                    ImportedProduct::new(lod1_wrong_kind, NpakEntryKind::Raw, vec![1], vec![]),
                    material_product(plain_mat, Material3dDescriptor::default()),
                ],
            )
            .unwrap(),
        );
        write_model_scene(None);
        let error = cook(root, importers).unwrap_err();
        assert!(
            matches!(
                error.root_error(),
                DeliveryError::WrongProductKind {
                    owner,
                    reference,
                    expected: NpakEntryKind::Mesh,
                    actual: NpakEntryKind::Raw,
                } if *owner == model && *reference == lod1_wrong_kind
            ),
            "expected LOD1 WrongProductKind, got: {error}"
        );

        // Override material requiring UV1 also validates embedded LOD1.
        let mut override_importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut override_importers,
            "img",
            "3",
            ImportedBundle::primary_only(
                image.source_id(),
                NpakEntryKind::Image,
                image_bytes.clone(),
                vec![],
            ),
        );
        let plain_model_with_lod1 = ModelAsset::new(vec![ModelNode {
            id: entity(1),
            name: "MeshNode".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            primitives: vec![ModelPrimitive {
                mesh: lod0,
                material: Some(plain_mat),
            }],
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        }])
        .unwrap()
        .with_primitive_lods(vec![vec![
            ModelPrimitiveLod {
                mesh: lod0,
                triangle_count: 2,
                geometric_error: 0.0,
                max_distance: Some(10.0),
                bounds: None,
            },
            ModelPrimitiveLod {
                mesh: lod1_no_uv1,
                triangle_count: 1,
                geometric_error: 0.1,
                max_distance: None,
                bounds: None,
            },
        ]])
        .unwrap();
        add_bundle(
            root,
            &mut override_importers,
            "model",
            "lod-override",
            ImportedBundle::new(
                ImportedProduct::new(
                    model,
                    NpakEntryKind::Model,
                    plain_model_with_lod1.encode_cooked().unwrap(),
                    plain_model_with_lod1
                        .dependencies()
                        .map(|(r, _)| r)
                        .collect(),
                ),
                vec![
                    make_lod_mesh(lod0, true, 2),
                    make_lod_mesh(lod1_no_uv1, false, 1),
                    material_product(plain_mat, Material3dDescriptor::default()),
                    material_product(mtoon_uv1, mtoon_desc.clone()),
                ],
            )
            .unwrap(),
        );
        write_model_scene(Some(mtoon_uv1));
        let error = cook(root, override_importers).unwrap_err();
        assert!(
            error.to_string().contains(&format!(
                "mesh {lod1_no_uv1} lacks UV set 1 required by material {mtoon_uv1}"
            )),
            "expected override LOD1 UV1 rejection, got: {error}"
        );

        // Valid LOD1 with UV1 succeeds and remains optional/lazy (not in model.dependencies()).
        let mut ok_importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut ok_importers,
            "img",
            "4",
            ImportedBundle::primary_only(
                image.source_id(),
                NpakEntryKind::Image,
                image_bytes,
                vec![],
            ),
        );
        let ok_model = ModelAsset::new(vec![ModelNode {
            id: entity(1),
            name: "MeshNode".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            primitives: vec![ModelPrimitive {
                mesh: lod0,
                material: Some(mtoon_uv1),
            }],
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        }])
        .unwrap()
        .with_primitive_lods(vec![vec![
            ModelPrimitiveLod {
                mesh: lod0,
                triangle_count: 2,
                geometric_error: 0.0,
                max_distance: Some(10.0),
                bounds: None,
            },
            ModelPrimitiveLod {
                mesh: lod1_uv1,
                triangle_count: 1,
                geometric_error: 0.1,
                max_distance: None,
                bounds: None,
            },
        ]])
        .unwrap();
        assert!(!ok_model.dependencies().any(|(r, _)| r == lod1_uv1));
        add_bundle(
            root,
            &mut ok_importers,
            "model",
            "lod-ok",
            ImportedBundle::new(
                ImportedProduct::new(
                    model,
                    NpakEntryKind::Model,
                    ok_model.encode_cooked().unwrap(),
                    ok_model.dependencies().map(|(r, _)| r).collect(),
                ),
                vec![
                    make_lod_mesh(lod0, true, 2),
                    make_lod_mesh(lod1_uv1, true, 1),
                    material_product(mtoon_uv1, mtoon_desc),
                ],
            )
            .unwrap(),
        );
        write_model_scene(None);
        let report = cook(root, ok_importers).unwrap();
        let archive = NpakArchive::open(&report.archive).unwrap();
        archive
            .read_product_kind(lod1_uv1, NpakEntryKind::Mesh)
            .unwrap();
    }

    // 3. P2-2: Valid NCHR paired with mismatched ModelAsset (wrong entity UUID) rejected by Cook.
    {
        let mut importers = default_importers().unwrap();
        let mismatched_rig = CharacterRigAsset {
            spec_version: CharacterRigSpecVersion::Vrm1,
            skeleton: vec![CharacterSkeletonBone {
                bone_index: 0,
                node_index: 0,
                entity_id: entity(99),
                name: "WrongEntity".into(),
                parent_bone: None,
            }],
            humanoid_bones: std::collections::BTreeMap::from([("hips".into(), 0)]),
            spring_bone: None,
            node_constraints: Vec::new(),
            look_at: None,
            expressions: None,
        }
        .encode_cooked()
        .unwrap();
        let model_asset = ModelAsset::new(vec![node(1, &[])])
            .unwrap()
            .with_character_rig(rig_ref)
            .unwrap();
        add_bundle(
            root,
            &mut importers,
            "model",
            "rig-mismatch",
            ImportedBundle::new(
                ImportedProduct::new(
                    model,
                    NpakEntryKind::Model,
                    model_asset.encode_cooked().unwrap(),
                    model_asset.dependencies().map(|(r, _)| r).collect(),
                ),
                vec![ImportedProduct::new(
                    rig_ref,
                    NpakEntryKind::CharacterRig,
                    mismatched_rig,
                    vec![],
                )],
            )
            .unwrap(),
        );
        write_model_scene(None);
        let error = cook(root, importers).unwrap_err();
        assert!(
            error.to_string().contains("does not match model"),
            "expected NCHR/Model mismatch rejection in Cook, got: {error}"
        );
    }

    // 4. P1-3: PoseDatabase wrong dependency kind, count mismatch, and pairing mismatch rejected by Cook.
    #[cfg(feature = "baozi-importer")]
    {
        use nara_asset::{AssetMeta, AssetSourcePath, ImportContext};

        let glb = include_bytes!("../fixtures/baozi_extended/RiggedSimple/RiggedSimple.glb");
        let meta = AssetMeta::from_ron(format!(
            r#"AssetMeta(id: "{MODEL}", importer: "nara.baozi", settings: ())"#
        ))
        .unwrap();
        let path = AssetSourcePath::new("assets/rigged.glb").unwrap();
        let ctx = ImportContext::new(&meta, "test").with_source_path(&path);
        let imported = nara_import_baozi::import_with_report(glb, &ctx).unwrap();
        let standalone_clip_ref = imported
            .animations
            .iter()
            .find_map(|anim| anim.skeletal_clip)
            .unwrap();
        let standalone_clip_bytes = imported
            .bundle
            .get(standalone_clip_ref)
            .unwrap()
            .bytes
            .clone();
        let pose_db = nara_import_baozi::cook_pose_database(glb, &ctx, None).unwrap();
        let raw_db_bytes = pose_db.database_product.bytes;
        let hot_bytes = pose_db.hot_clip_products[0].bytes.clone();

        let db_ref = named(model, "pdb-only");
        let hot_ref = named(model, "pdb-hot-0");
        let wrong_kind_ref = named(model, "pdb-hot-raw");
        let wrong_pclip_ref = named(model, "pdb-hot-wrong");

        let make_db_bundle = |db_deps: Vec<AssetProductRef>, extra: Vec<ImportedProduct>| {
            let model_asset = ModelAsset::new(vec![node(1, &[])])
                .unwrap()
                .with_typed_clips(vec![ModelTypedClip {
                    product: db_ref,
                    kind: ModelClipKind::PoseDatabase,
                }])
                .unwrap();
            let mut subs = vec![ImportedProduct::new(
                db_ref,
                NpakEntryKind::PoseDatabase,
                raw_db_bytes.clone(),
                db_deps,
            )];
            subs.extend(extra);
            ImportedBundle::new(
                ImportedProduct::new(
                    model,
                    NpakEntryKind::Model,
                    model_asset.encode_cooked().unwrap(),
                    model_asset.dependencies().map(|(r, _)| r).collect(),
                ),
                subs,
            )
            .unwrap()
        };

        // 4a. Valid PDB0-only cook persists NPDB hot clip table in NPAK.
        let mut ok_importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut ok_importers,
            "model",
            "pdb-ok",
            make_db_bundle(
                vec![hot_ref],
                vec![ImportedProduct::new(
                    hot_ref,
                    NpakEntryKind::SkeletalClip,
                    hot_bytes.clone(),
                    vec![],
                )],
            ),
        );
        write_model_scene(None);
        let report = cook(root, ok_importers).unwrap();
        let archive = NpakArchive::open(&report.archive).unwrap();
        let cooked_db_bytes = archive
            .read_product_kind(db_ref, NpakEntryKind::PoseDatabase)
            .unwrap();
        let decoded_db = nara_animation::PoseDatabaseAsset::from_cooked(&cooked_db_bytes).unwrap();
        assert_eq!(decoded_db.hot_clips(), &[hot_ref]);
        drop(archive);

        // 4b. Wrong dependency kind (Raw instead of SkeletalClip) -> WrongProductKind.
        let mut wrong_kind_importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut wrong_kind_importers,
            "model",
            "pdb-wrong-kind",
            make_db_bundle(
                vec![wrong_kind_ref],
                vec![ImportedProduct::new(
                    wrong_kind_ref,
                    NpakEntryKind::Raw,
                    vec![0],
                    vec![],
                )],
            ),
        );
        let error = cook(root, wrong_kind_importers).unwrap_err();
        assert!(
            matches!(
                error.root_error(),
                DeliveryError::WrongProductKind {
                    owner,
                    reference,
                    expected: NpakEntryKind::SkeletalClip,
                    actual: NpakEntryKind::Raw,
                } if *owner == db_ref && *reference == wrong_kind_ref
            ),
            "expected WrongProductKind for PoseDatabase hot dep, got: {error}"
        );

        // 4c. Hot-clip count mismatch (0 deps for 1-clip PDB0) -> rejected.
        let mut bad_count_importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut bad_count_importers,
            "model",
            "pdb-bad-count",
            make_db_bundle(vec![], vec![]),
        );
        let error = cook(root, bad_count_importers).unwrap_err();
        assert!(
            error.to_string().contains("hot clip dependencies"),
            "expected hot clip count mismatch, got: {error}"
        );

        // 4d. Pairing mismatch (valid PCLIP with different content_hash) -> rejected.
        let mut bad_pair_importers = default_importers().unwrap();
        add_bundle(
            root,
            &mut bad_pair_importers,
            "model",
            "pdb-bad-pair",
            make_db_bundle(
                vec![wrong_pclip_ref],
                vec![ImportedProduct::new(
                    wrong_pclip_ref,
                    NpakEntryKind::SkeletalClip,
                    standalone_clip_bytes,
                    vec![],
                )],
            ),
        );
        let error = cook(root, bad_pair_importers).unwrap_err();
        assert!(
            error.to_string().contains("does not match PDB0 header"),
            "expected PDB0 pairing mismatch rejection, got: {error}"
        );
    }
}

#[cfg(feature = "baozi-importer")]
#[test]
fn rigged_simple_glb_preserves_non_ascending_preorder_into_animation_graph_player() {
    use nara_animation::prelude::{
        AnimationGraph, AnimationGraphPlayer, AnimationNode, AnimationPlugin, ClipNode,
        CompiledSkinLayout, SkeletalClipAsset, SkinPoseBuffer3d,
    };
    use nara_app::App;
    use nara_asset::{AssetMeta, AssetPlugin, AssetServer, AssetSourcePath, Assets, ImportContext};
    use nara_scene::spatial::{SpatialPlugin, Transform};
    use std::time::Duration;

    let glb = include_bytes!("../fixtures/baozi_extended/RiggedSimple/RiggedSimple.glb");
    let meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id: "{MODEL}", importer: "nara.baozi", settings: ())"#
    ))
    .unwrap();
    let path = AssetSourcePath::new("assets/RiggedSimple.glb").unwrap();
    let ctx = ImportContext::new(&meta, "test").with_source_path(&path);

    let imported = nara_import_baozi::import_with_report(glb, &ctx).unwrap();
    let model = ModelAsset::from_cooked(&imported.bundle.primary().bytes).unwrap();

    // RiggedSimple has Armature.children = [3 (Bone), 2 (Cylinder)] — non-ascending!
    // Exact scene.nodes_preorder() puts Bone & Bone.001 BEFORE the mesh node.
    let names: Vec<&str> = model.nodes().iter().map(|n| n.name.as_str()).collect();
    let bone_idx = names.iter().position(|&n| n == "Bone").expect("Bone node");
    let bone_001_idx = names
        .iter()
        .position(|&n| n == "Bone.001")
        .expect("Bone.001 node");
    assert_eq!(model.nodes()[bone_001_idx].parent, Some(bone_idx as u32));
    assert!(
        bone_idx < bone_001_idx,
        "parent Bone must precede child Bone.001: {names:?}"
    );
    let mesh_node_idx = model
        .nodes()
        .iter()
        .position(|n| n.skin.is_some())
        .expect("skinned mesh node");
    assert!(
        bone_001_idx < mesh_node_idx,
        "non-ascending Armature.children = [3, 2] must place Bone.001 ({bone_001_idx}) before skinned mesh ({mesh_node_idx}): {names:?}"
    );

    let skin = model.nodes()[mesh_node_idx].skin.as_ref().unwrap();
    let skeleton = nara_asset::model::SkeletonAsset::from_cooked(
        &imported.bundle.get(skin.skeleton).unwrap().bytes,
    )
    .unwrap();
    let pclip_ref = imported
        .animations
        .iter()
        .find_map(|a| a.skeletal_clip)
        .expect("RiggedSimple PCLIP");
    let pclip =
        SkeletalClipAsset::from_bytes(imported.bundle.get(pclip_ref).unwrap().bytes.clone())
            .unwrap();
    let prop_clip_ref = imported.animations[0].clip;
    let prop_clip = nara_animation::PropertyAnimationClip::from_cooked(
        &imported.bundle.get(prop_clip_ref).unwrap().bytes,
    )
    .unwrap();

    let layout =
        std::sync::Arc::new(CompiledSkinLayout::try_from_model_skin(&model, 0, &skeleton).unwrap());
    assert_eq!(layout.bone_count(), model.nodes().len());
    for i in 0..model.nodes().len() {
        assert_eq!(layout.scene_node_to_dfs(i).unwrap().index(), i);
    }

    // Play PCLIP through AnimationGraphPlayer + SkinPoseBuffer3d at t = 0.5s.
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, AnimationPlugin))
        .unwrap();
    let (bone_entity, bone_001_entity) = {
        let world = app.world_mut().unwrap();
        let entities: Vec<_> = model
            .nodes()
            .iter()
            .map(|n| {
                world
                    .spawn(Transform::try_from_affine(n.local_transform).unwrap())
                    .id()
            })
            .collect();
        let clip_handle = world
            .resource_mut::<AssetServer>()
            .reserve_anonymous::<SkeletalClipAsset>()
            .unwrap();
        world
            .resource_mut::<Assets<SkeletalClipAsset>>()
            .insert(clip_handle, pclip);
        let graph =
            AnimationGraph::new_skeletal(AnimationNode::Clip(ClipNode::skeletal(clip_handle)), [])
                .unwrap();
        let graph_handle = world
            .resource_mut::<AssetServer>()
            .reserve_anonymous::<AnimationGraph>()
            .unwrap();
        world
            .resource_mut::<Assets<AnimationGraph>>()
            .insert(graph_handle, graph);
        let buffer = SkinPoseBuffer3d::from_layout(layout).with_scene_entities(&entities);
        world.spawn((AnimationGraphPlayer::new(graph_handle), buffer));
        (entities[bone_idx], entities[bone_001_idx])
    };

    // Play PCLIP through AnimationGraphPlayer + SkinPoseBuffer3d across 20 x 50ms = 1.0s
    // (avoiding single-frame max_delta clamping).
    for _ in 0..20 {
        app.update_with_delta(Duration::from_millis(50)).unwrap();
    }
    let sample_at = Duration::from_secs(1);
    let world = app.world();
    let bone_rest = Transform::try_from_affine(model.nodes()[bone_idx].local_transform).unwrap();
    let bone_001_rest =
        Transform::try_from_affine(model.nodes()[bone_001_idx].local_transform).unwrap();
    let bone_live = *world.get::<Transform>(bone_entity).unwrap();
    let bone_001_live = *world.get::<Transform>(bone_001_entity).unwrap();

    // Cross-check against ground-truth PropertyAnimationClip tracks for Bone and Bone.001.
    let bone_001_uuid = model.nodes()[bone_001_idx].id;
    let prop_rot_track = prop_clip
        .tracks()
        .iter()
        .find(|t| t.target_child == Some(bone_001_uuid) && t.path.to_string() == "rotation")
        .expect("Bone.001 rotation track in RiggedSimple");
    let expected_rot = match prop_rot_track.sample(sample_at).as_ref() {
        nara_animation::KeyframeValue::Quat(q) => *q,
        other => panic!("unexpected rotation sample: {other:?}"),
    };

    // Bone.001 must have moved significantly away from rest and match the property clip rotation,
    // while un-animated Bone must remain at its rest rotation!
    assert!(
        bone_001_live.rotation.dot(bone_001_rest.rotation).abs() < 0.99,
        "Bone.001 must receive RiggedSimple animation rotation (live {:?}, rest {:?}, expected {:?})",
        bone_001_live.rotation,
        bone_001_rest.rotation,
        expected_rot
    );
    assert!(
        bone_001_live.rotation.dot(expected_rot).abs() > 0.995,
        "Bone.001 PCLIP rotation {:?} must match PropertyAnimationClip {:?}",
        bone_001_live.rotation,
        expected_rot
    );
    assert!(
        bone_live.rotation.dot(bone_rest.rotation).abs() > 0.999,
        "Bone must NOT receive Bone.001's animation (got {:?}, rest {:?})",
        bone_live.rotation,
        bone_rest.rotation
    );
}

#[test]
fn custom_texture_graph_requires_uv0_only_for_mesh_coordinates() {
    let project = project();
    let root = project.path();
    let mut importers = default_importers().unwrap();
    let mesh = primary(GEOMETRY);
    let material = primary(MODEL);
    let shader = "0193a100-1111-7000-8000-000000000405";
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 4],
    )
    .unwrap();
    add_bundle(
        root,
        &mut importers,
        "graph-image",
        "1",
        ImportedBundle::primary_only(
            primary(IMAGE).source_id(),
            NpakEntryKind::Image,
            image.encode_cooked().unwrap(),
            vec![],
        ),
    );
    add_bundle(
        root,
        &mut importers,
        "graph-mesh",
        "1",
        ImportedBundle::new(
            mesh_product_with_uvs(mesh, false, false, MeshTopology::TriangleList),
            vec![],
        )
        .unwrap(),
    );
    write_asset(
        root,
        "graph.mat3d.ron",
        material.source_id(),
        nara_asset::MATERIAL_3D_IMPORTER,
        &format!(
            r#"(custom_shader:Some((shader:(source:"{shader}",product:(kind:"primary")),textures:[(slot:0,texture:(source:"{IMAGE}",product:(kind:"primary")))])))"#
        ),
    );
    let mut draw = row();
    draw.set(&Mesh3d::product(mesh)).unwrap();
    draw.set(&StandardMaterial::product(material)).unwrap();
    write_scene(root, draw);
    let graph = r#"(schema:1,domain:Surface3d,tier:LeanPbr,textures:{"albedo":(slot:0)},nodes:{1:Uv,2:SampleTexture2d(slot:0,uv:(node:1)),3:Swizzle(value:(node:2),mask:"rgb"),4:ConstFloat(1.0),5:SurfaceOutput(base_color:(node:3),roughness:(node:4),metallic:(node:4),emissive:(node:3),normal_strength:(node:4),alpha:(node:4))})"#;
    let check = |text: &str| {
        write_asset(
            root,
            "paint.shadergraph.ron",
            primary(shader).source_id(),
            nara_asset::SHADER_GRAPH_IMPORTER,
            text,
        );
        cook(root, importers.clone())
    };
    for _ in 0..2 {
        let error = check(graph).unwrap_err();
        assert!(error.to_string().contains("lacks UV set 0"), "{error}");
    }
    check(&graph.replace("1:Uv", "1:ConstVec2((0.5,0.5))")).unwrap();
}
