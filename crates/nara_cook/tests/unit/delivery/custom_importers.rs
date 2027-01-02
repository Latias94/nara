use super::*;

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
