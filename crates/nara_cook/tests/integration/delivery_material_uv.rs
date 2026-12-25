use std::{fs, path::Path};

use nara_asset::{
    AssetProductRef, ImportedBundle, ImportedProduct, ImporterRegistry, NpakEntryKind,
    convex_hull::{
        ConvexHull3d, ConvexHullSetAsset, convex_collision_kind, convex_collision_product,
    },
    cooked::{AssetBuildManifest, NpakArchive, SegmentId},
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ModelAsset, ModelNode,
        ModelPrimitive, TextureBinding3d, TextureUvSet,
    },
};
use nara_cook::{
    delivery::{DeliveryError, DeliveryReport, cook_project_with_importers, default_importers},
    process::ProjectTrust,
    schema::builtin_subsystem_schemas,
};
use nara_core::{Affine3A, AssetId, EntityUuid, Vec2, Vec3};
use nara_pbr_shader::{PsoManifest, PsoPassMask};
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
        mesh: without_uv.into(),
        min_distance: 8.0,
        max_screen_fraction: None,
    });
    let mut lod_row = row();
    lod_row.set(&multi).unwrap();
    check(lod_row, true);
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
