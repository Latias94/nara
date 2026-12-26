use std::{fs, path::Path};

use nara_asset::{
    AssetProductRef, ImporterRegistry, NpakEntryKind,
    cooked::NpakArchive,
    model::{Material3dAsset, ModelAsset},
};
use nara_cook::{
    delivery::{
        DeliveryError, DeliveryReport, cook_project, cook_project_with_importers, default_importers,
    },
    diagnostics::Diagnostic,
    process::ProjectTrust,
};
use nara_project::workflow::inspect::inspect_asset;

use nara_cook::test_fixtures::baozi as fixture;

const GLTF: &str = "assets/gltf/panel.gltf";
const MATERIAL_SLOT: &str = "material:name:Paint";
const TEXTURE_SLOT: &str = "image:srgb:uri:textures/albedo.png";
const EXTERNAL_IMAGE: &str = "a3f0ba10-0100-7000-8000-000000000016";
const EXTERNAL_RAW: &str = "a3f0ba10-0100-7000-8000-000000000011";
const MISSING: &str = "a3f0ba10-0100-7000-8000-000000000099";

fn primary(id: &str) -> AssetProductRef {
    AssetProductRef::primary(id.parse().unwrap())
}

fn cook(project: &Path) -> DeliveryReport {
    cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap()
}

fn write_model_settings(
    root: &Path,
    material: Option<(&str, AssetProductRef)>,
    texture: Option<(&str, AssetProductRef)>,
) {
    let id = fixture::GLTF_ID;
    let target = |reference: AssetProductRef| {
        let source = reference.source_id();
        let product = reference.product().as_subproduct().map_or_else(
            || r#"(kind: "primary")"#.into(),
            |id| format!(r#"(kind: "subproduct", id: "{id}")"#),
        );
        format!(r#"(source: "{source}", product: {product})"#)
    };
    let overrides = |entry: Option<(&str, AssetProductRef)>| {
        entry.map_or_else(String::new, |(slot, reference)| {
            format!(r#""{slot}": {}"#, target(reference))
        })
    };
    let materials = overrides(material);
    let textures = overrides(texture);
    fs::write(
        root.join(format!("{GLTF}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "nara.baozi", settings: (material_overrides: {{{materials}}}, texture_overrides: {{{textures}}}))"#),
    ).unwrap();
}

fn read_gltf(root: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(root.join(GLTF)).unwrap()).unwrap()
}

fn add_material(gltf: &mut serde_json::Value, name: &str) {
    let mut material = gltf["materials"][0].clone();
    material["name"] = name.into();
    gltf["materials"].as_array_mut().unwrap().push(material);
    let primitives = gltf["meshes"][0]["primitives"].as_array_mut().unwrap();
    let mut primitive = primitives[0].clone();
    primitive["material"] = 1.into();
    primitives.push(primitive);
}

fn external_paint() -> AssetProductRef {
    AssetProductRef::named(primary(fixture::OBJ_ID).source_id(), "material:obj:Paint").unwrap()
}

fn remap_project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    fixture::write_project(project.path()).unwrap();
    let gltf_id = fixture::GLTF_ID;
    fs::write(
        project.path().join("nara.toml"),
        format!("[project]\nname = 'Remap fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{gltf_id}']\n"),
    ).unwrap();
    project
}

#[test]
fn cook_follows_material_and_texture_remaps_and_rekeys_nic1_after_a_sidecar_edit() {
    let project = remap_project();
    let root = project.path();
    let model_path = root.join(GLTF);
    let mut gltf = read_gltf(root);
    add_material(&mut gltf, "Glass");
    fs::write(&model_path, serde_json::to_vec(&gltf).unwrap()).unwrap();

    let model_ref = primary(fixture::GLTF_ID);
    let paint = external_paint();
    let image = primary(EXTERNAL_IMAGE);
    let glass = AssetProductRef::named(model_ref.source_id(), "material:name:Glass").unwrap();
    let embedded_paint = AssetProductRef::named(model_ref.source_id(), MATERIAL_SLOT).unwrap();
    let embedded_image = AssetProductRef::named(model_ref.source_id(), TEXTURE_SLOT).unwrap();
    write_model_settings(
        root,
        Some((MATERIAL_SLOT, paint)),
        Some((TEXTURE_SLOT, image)),
    );

    let inspect = inspect_asset(root, GLTF).unwrap().model.unwrap();
    assert_eq!(inspect.material_slots[MATERIAL_SLOT], paint);
    assert_eq!(inspect.texture_slots[TEXTURE_SLOT], image);
    let cold = cook(root);
    assert_eq!((cold.cache_hits, cold.cache_misses), (0, 3));
    let bytes = fs::read(&cold.archive).unwrap();
    let warm = cook(root);
    assert_eq!((warm.cache_hits, warm.cache_misses), (3, 0));
    assert_eq!(fs::read(&warm.archive).unwrap(), bytes);

    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    let model = ModelAsset::from_cooked(
        &archive
            .read_product_kind(model_ref, NpakEntryKind::Model)
            .unwrap(),
    )
    .unwrap();
    let materials = model
        .nodes()
        .iter()
        .flat_map(|node| &node.primitives)
        .map(|primitive| primitive.material)
        .collect::<Vec<_>>();
    assert_eq!(materials, [Some(paint), Some(glass)]);
    assert!(
        archive
            .read_product_kind(paint, NpakEntryKind::Material3d)
            .is_ok()
    );
    assert!(
        archive
            .read_product_kind(image, NpakEntryKind::Image)
            .is_ok()
    );
    assert!(archive.entry_product(embedded_paint).is_none());
    assert!(archive.entry_product(embedded_image).is_none());
    let glass_texture = |archive: &NpakArchive| {
        Material3dAsset::from_cooked(
            &archive
                .read_product_kind(glass, NpakEntryKind::Material3d)
                .unwrap(),
        )
        .unwrap()
        .descriptor()
        .base_color_texture
        .as_ref()
        .unwrap()
        .texture
        .product_ref()
        .unwrap()
    };
    assert_eq!(glass_texture(&archive), image);

    write_model_settings(root, Some((MATERIAL_SLOT, paint)), None);
    let changed = cook(root);
    assert_eq!((changed.cache_hits, changed.cache_misses), (1, 1));
    let changed = NpakArchive::from_bytes(fs::read(changed.archive).unwrap()).unwrap();
    assert_eq!(glass_texture(&changed), embedded_image);
    assert!(changed.entry_product(image).is_none());

    write_model_settings(
        root,
        Some((MATERIAL_SLOT, paint)),
        Some((TEXTURE_SLOT, image)),
    );
    let restored = cook(root);
    assert_eq!((restored.cache_hits, restored.cache_misses), (3, 0));
    assert_eq!(fs::read(restored.archive).unwrap(), bytes);
}

#[test]
fn cook_reports_missing_and_wrong_kind_override_targets() {
    let project = remap_project();
    let root = project.path();
    let model = primary(fixture::GLTF_ID);
    let material = AssetProductRef::named(model.source_id(), MATERIAL_SLOT).unwrap();
    let missing = primary(MISSING);
    let raw = primary(EXTERNAL_RAW);
    let cook = || cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    for (material_target, texture_target, expected_owner, expected_kind) in [
        (Some(missing), None, model, NpakEntryKind::Material3d),
        (None, Some(missing), material, NpakEntryKind::Image),
    ] {
        write_model_settings(
            root,
            material_target.map(|target| (MATERIAL_SLOT, target)),
            texture_target.map(|target| (TEXTURE_SLOT, target)),
        );
        let error = cook();
        assert!(
            matches!(
                error.root_error(),
                DeliveryError::MissingProduct { reference, owner: Some(owner), owner_path: Some(path), .. }
                    if *reference == missing && *owner == expected_owner && path == GLTF
            ),
            "{error}"
        );
        let diagnostic = Diagnostic::from(&error);
        assert_eq!(diagnostic.code, "nara.delivery.missing_product");
        assert_eq!(diagnostic.product_ref, Some(missing));
        assert_eq!(diagnostic.owner_ref, Some(expected_owner));

        write_model_settings(
            root,
            material_target.map(|_| (MATERIAL_SLOT, raw)),
            texture_target.map(|_| (TEXTURE_SLOT, raw)),
        );
        let error = cook();
        assert!(
            matches!(
                error.root_error(),
                DeliveryError::WrongProductKind { reference, owner, expected, actual: NpakEntryKind::Raw }
                    if *reference == raw && *owner == expected_owner && *expected == expected_kind
            ),
            "{error}"
        );
        let diagnostic = Diagnostic::from(&error);
        assert_eq!(diagnostic.code, "nara.delivery.wrong_product_kind");
        assert_eq!(diagnostic.product_ref, Some(raw));
        assert_eq!(diagnostic.owner_ref, Some(expected_owner));
    }
}

#[test]
fn cook_rejects_a_remapped_material_with_a_missing_uv_set_on_cold_and_warm_cache() {
    const DONOR: &str = "a3f0ba10-0100-7000-8000-000000000021";
    let project = remap_project();
    let root = project.path();
    let report = inspect_asset(root, GLTF).unwrap();
    let mesh = report
        .model
        .unwrap()
        .nodes
        .into_iter()
        .flat_map(|node| node.primitives)
        .next()
        .unwrap()
        .mesh;
    let mut gltf = read_gltf(root);
    let attributes = &mut gltf["meshes"][0]["primitives"][0]["attributes"];
    assert!(attributes.get("TEXCOORD_0").is_some());
    assert!(attributes.get("TEXCOORD_1").is_none());
    attributes["TEXCOORD_1"] = attributes["TEXCOORD_0"].clone();
    gltf["materials"][0]["pbrMetallicRoughness"]["baseColorTexture"]["texCoord"] = 1.into();
    fs::write(
        root.join("assets/gltf/donor.gltf"),
        serde_json::to_vec(&gltf).unwrap(),
    )
    .unwrap();
    let importer_id = nara_import_baozi::IMPORTER_ID;
    fs::write(
        root.join("assets/gltf/donor.gltf.meta"),
        format!(r#"AssetMeta(id: "{DONOR}", importer: "{importer_id}", settings: ())"#),
    )
    .unwrap();
    let material = AssetProductRef::named(DONOR.parse().unwrap(), MATERIAL_SLOT).unwrap();
    write_model_settings(root, Some((MATERIAL_SLOT, material)), None);

    let layout = nara_core::ProjectWorkspaceLayout::new(root);
    let assert_missing_uv = |error: DeliveryError| {
        assert!(
            matches!(&error, DeliveryError::Asset { path, message, .. }
            if path == GLTF && message.contains(&format!("mesh {mesh} lacks UV set 1 required by material {material}"))),
            "{error}"
        );
        assert!(!layout.cook_archive().exists());
    };
    assert!(!layout.import_cache_dir().exists());
    assert_missing_uv(cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err());

    // The second cook can only reach UV validation by resolving both bundles from NIC1.
    let stock = default_importers().unwrap();
    let version = stock.get(importer_id).unwrap().version();
    let mut cached_only = ImporterRegistry::new();
    cached_only
        .register_adapter(importer_id, version, |_, _| {
            panic!("expected the Baozi NIC1 cache to be warm")
        })
        .unwrap();
    assert_missing_uv(
        cook_project_with_importers(root, ProjectTrust::Untrusted, cached_only, || false, |_| {})
            .unwrap_err(),
    );
}

#[test]
fn inspect_reports_writable_ordinal_slots_for_invalid_gltf_labels_with_stable_product_ids() {
    const MATERIAL: &str = "material:gltf:0";
    const TEXTURE: &str = "image:srgb:gltf:0";
    let project = remap_project();
    let root = project.path();
    let mut gltf = read_gltf(root);
    gltf["materials"][0]["name"] = "   ".into();
    gltf["images"][0]["name"] = "Diffuse\tTexture".into();
    fs::write(root.join(GLTF), serde_json::to_vec(&gltf).unwrap()).unwrap();

    let inspect = || inspect_asset(root, GLTF).unwrap();
    let model = inspect().model.unwrap();
    let source = primary(fixture::GLTF_ID).source_id();
    let material = AssetProductRef::named(source, "material:name:   ").unwrap();
    let image = AssetProductRef::named(source, "image:srgb:name:Diffuse\tTexture").unwrap();
    assert_eq!(model.material_slots.len(), 1);
    assert_eq!(model.material_slots[MATERIAL], material);
    assert_eq!(model.texture_slots[TEXTURE], image);

    let external_image = primary(EXTERNAL_IMAGE);
    write_model_settings(root, None, Some((TEXTURE, external_image)));
    let report = inspect();
    assert_eq!(report.model.unwrap().texture_slots[TEXTURE], external_image);
    let material_product = report
        .products
        .iter()
        .find(|product| product.reference == material)
        .unwrap();
    assert!(material_product.dependencies.contains(&external_image));
    assert!(
        report
            .products
            .iter()
            .all(|product| product.reference != image)
    );

    let paint = external_paint();
    write_model_settings(root, Some((MATERIAL, paint)), None);
    let report = inspect();
    let model = report.model.unwrap();
    assert_eq!(model.material_slots[MATERIAL], paint);
    assert!(
        model
            .nodes
            .iter()
            .flat_map(|node| &node.primitives)
            .any(|primitive| primitive.material == Some(paint))
    );
    assert!(
        report
            .products
            .iter()
            .all(|product| product.reference != material)
    );
}

#[test]
fn duplicate_material_warning_identifies_the_slot_when_its_product_was_overridden() {
    const OVERRIDDEN: &str = "material:gltf:0";
    const RETAINED: &str = "material:gltf:1";
    let project = remap_project();
    let root = project.path();
    let mut gltf = read_gltf(root);
    add_material(&mut gltf, "Paint");
    fs::write(root.join(GLTF), serde_json::to_vec(&gltf).unwrap()).unwrap();
    write_model_settings(root, Some((OVERRIDDEN, external_paint())), None);

    let report = inspect_asset(root, GLTF).unwrap();
    let embedded = |slot| AssetProductRef::named(report.asset_id, slot).unwrap();
    assert!(
        report
            .products
            .iter()
            .all(|product| product.reference != embedded(OVERRIDDEN))
    );
    let warning = |slot| {
        report
            .diagnostics
            .iter()
            .find(|diagnostic| {
                diagnostic.code == "nara.import.duplicate_material_name"
                    && diagnostic.slot.as_deref() == Some(slot)
            })
            .unwrap()
    };
    let overridden = warning(OVERRIDDEN);
    assert_eq!(overridden.asset_id, Some(report.asset_id));
    assert_eq!(overridden.path.as_deref(), Some(GLTF));
    assert!(
        serde_json::to_value(overridden)
            .unwrap()
            .get("product_ref")
            .is_none()
    );
    assert_eq!(warning(RETAINED).product_ref, Some(embedded(RETAINED)));
    assert!(
        report
            .products
            .iter()
            .any(|product| product.reference == embedded(RETAINED))
    );
}
