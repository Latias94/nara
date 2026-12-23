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
    let state = root.join(".nara");
    let assets = root.join("assets");
    fs::create_dir(&state).unwrap();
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
