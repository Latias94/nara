#![cfg(all(
    feature = "2d",
    not(feature = "3d"),
    any(target_os = "linux", target_os = "macos", windows)
))]

use std::fs;

use nara_asset::{NpakEntryKind, cooked::NpakArchive};
use nara_cook::{
    delivery::{cook_project, default_importers, verify_bake_archive},
    process::ProjectTrust,
};

#[test]
fn cooks_sprite_shaders_and_retires_previous_3d_pipeline_manifests() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let state = nara_core::ProjectWorkspaceLayout::new(root).cook_dir();
    let assets = root.join("assets");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir(&assets).unwrap();
    for name in ["pso_manifest.json", "pso_manifest.npso"] {
        fs::write(state.join(name), b"previous 3D Cook artifact").unwrap();
    }

    let shader_id = "0193a100-1111-7000-8000-000000000001";
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname = '2D Cook'\nversion = '0.1.0'\n[delivery]\nassets = ['{shader_id}']\n"
        ),
    )
    .unwrap();
    fs::write(
        assets.join("sprite.2d.wgsl"),
        "fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> { return sampled * tint * material_parameters.color; }",
    )
    .unwrap();
    fs::write(
        assets.join("sprite.2d.wgsl.meta"),
        format!(r#"AssetMeta(id: "{shader_id}", importer: "nara.shader-2d", settings: ())"#),
    )
    .unwrap();
    let stock = default_importers().unwrap();
    assert!(stock.get(nara_asset::SHADER_3D_IMPORTER).is_none());

    let report = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert!(report.pso_manifest.is_none());
    assert!(report.pso_manifest_cooked.is_none());
    for name in ["pso_manifest.json", "pso_manifest.npso", "cook-pending"] {
        assert!(!state.join(name).exists(), "stale Cook file {name}");
    }
    let archive = NpakArchive::open(&report.archive).unwrap();
    let shader_id = shader_id.parse().unwrap();
    assert!(
        !archive
            .read_kind(shader_id, NpakEntryKind::Shader2d)
            .unwrap()
            .is_empty()
    );
    let verified = verify_bake_archive(root, &assets).unwrap();
    assert!(
        verified
            .read_kind(shader_id, NpakEntryKind::Shader2d)
            .is_ok()
    );
}

#[test]
fn warm_schema_cache_cannot_smuggle_builtin_3d_link_components_past_2d_cook() {
    use nara_reflect::{
        ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    };

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let schema_path = root.join(nara_cook::schema::SCHEMA_CACHE_PATH);
    let assets = root.join("assets");
    fs::create_dir_all(schema_path.parent().unwrap()).unwrap();
    fs::create_dir(&assets).unwrap();

    let scene_id = "0193a100-1111-7000-8000-000000000002";
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname = '2D Cook Cache'\nversion = '0.1.0'\n[delivery]\nscenes = ['{scene_id}']\n"
        ),
    )
    .unwrap();
    fs::write(
        assets.join("entry.scene.ron"),
        format!("(schema_version: 1, id: \"{scene_id}\", entities: [])"),
    )
    .unwrap();
    fs::write(
        assets.join("entry.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{scene_id}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();

    let catalog = ComponentSchemaCatalog::from_components([ComponentSchema::new(
        ComponentTypeId::new("nara.CloudWeatherMap3d"),
        "CloudWeatherMap3d",
        ComponentSchemaVersion(1),
    )])
    .unwrap();
    fs::write(schema_path, catalog.to_json_string().unwrap()).unwrap();

    let error = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(
        error.to_string().contains("schema-3d")
            && error.to_string().contains("nara.CloudWeatherMap3d"),
        "{error}"
    );
}

#[test]
fn cook_2d_rejects_skeletal_and_pose_db_products_but_validates_character_rig() {
    use std::collections::BTreeMap;

    use nara_asset::{
        ImportedBundle,
        model::{CharacterRigAsset, CharacterRigSpecVersion, CharacterSkeletonBone},
    };
    use nara_cook::delivery::cook_project_with_importers;
    use nara_core::EntityUuid;

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();

    let asset_id = "0193a100-1111-7000-8000-000000000009";
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname = '2D Character Products'\nversion = '0.1.0'\n[delivery]\nassets = ['{asset_id}']\n"
        ),
    )
    .unwrap();
    fs::write(assets.join("payload.bin"), b"fixture").unwrap();
    fs::write(
        assets.join("payload.bin.meta"),
        format!(r#"AssetMeta(id: "{asset_id}", importer: "fixture.payload", settings: ())"#),
    )
    .unwrap();

    let cook_kind = |version: &str, kind: NpakEntryKind, bytes: Vec<u8>| {
        let mut importers = default_importers().unwrap();
        importers
            .register_path_independent_adapter("fixture.payload", version, move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    kind,
                    bytes.clone(),
                    Vec::new(),
                ))
            })
            .unwrap();
        cook_project_with_importers(root, ProjectTrust::Untrusted, importers, || false, |_| {})
    };

    let err = cook_kind("clip", NpakEntryKind::SkeletalClip, b"PCLIP".to_vec()).unwrap_err();
    assert!(
        err.to_string()
            .contains("skeletal clip products require the 3d Cook feature"),
        "{err}"
    );

    let err = cook_kind("db", NpakEntryKind::PoseDatabase, b"PDB0".to_vec()).unwrap_err();
    assert!(
        err.to_string()
            .contains("pose database products require the 3d Cook feature"),
        "{err}"
    );

    let valid_rig = CharacterRigAsset {
        spec_version: CharacterRigSpecVersion::Vrm1,
        skeleton: vec![CharacterSkeletonBone {
            bone_index: 0,
            node_index: 0,
            entity_id: EntityUuid::try_from_uuid(
                "0193a100-1111-7000-8000-000000000099".parse().unwrap(),
            )
            .unwrap(),
            name: "hips".into(),
            parent_bone: None,
        }],
        humanoid_bones: BTreeMap::from([("hips".into(), 0)]),
        spring_bone: None,
        node_constraints: Vec::new(),
        look_at: None,
        expressions: None,
    }
    .encode_cooked()
    .unwrap();
    let report = cook_kind("rig-ok", NpakEntryKind::CharacterRig, valid_rig).unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    CharacterRigAsset::from_cooked(
        &archive
            .read_kind(asset_id.parse().unwrap(), NpakEntryKind::CharacterRig)
            .unwrap(),
    )
    .unwrap();
    drop(archive);

    let err = cook_kind("rig-bad", NpakEntryKind::CharacterRig, b"NCHR\x00".to_vec()).unwrap_err();
    assert!(err.to_string().contains("payload.bin"), "{err}");
}
