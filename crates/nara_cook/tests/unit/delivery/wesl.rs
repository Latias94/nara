use super::*;
use nara_asset::{ImportedBundle, SHADER_3D_IMPORTER, SHADER_LIB_IMPORTER};
use nara_pbr_shader::{
    MaterialLayoutTier, PSO_MANIFEST, PSO_MANIFEST_COOKED, PsoAlphaMode, PsoManifest,
    PsoManifestEntry, PsoPassMask, Shader3dAsset, stock_shader_digest,
};

mod material_3d;
include!("../../fixtures/shader_assets.rs");

#[test]
fn compute_delivery_embeds_reflection_and_tracks_feature_selected_companions() {
    use crate::delivery::product_validation;
    use nara_asset::COMPUTE_SHADER_IMPORTER;
    use nara_render_frame::shader::ComputeShaderAsset;

    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    declare_assets(project, &[SHADER]);
    write_asset(
        &assets,
        "tuning.wesl",
        SHARED_MODULE,
        SHADER_LIB_IMPORTER,
        "()",
        GAIN,
    );
    write_asset(
        &assets,
        "scale.compute.wesl",
        SHADER,
        COMPUTE_SHADER_IMPORTER,
        r#"(features: {"USE_LIBRARY": true})"#,
        r"import package::tuning::gain;
        @group(1) @binding(2) var<storage,read_write> data: array<f32>;
        @if(USE_LIBRARY) fn factor() -> f32 { return gain(); }
        @else fn factor() -> f32 { return 1.0; }
        @compute @workgroup_size(8, 2) fn scale() { data[0] = factor(); }",
    );
    let kind = NpakEntryKind::ComputeShader;
    assert_eq!(kind.to_wire(), 40);
    assert!(crate::check::is_shader_importer(COMPUTE_SHADER_IMPORTER));
    let id = SHADER.parse().unwrap();
    let cook = || {
        let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
        let archive = NpakArchive::from_bytes(fs::read(report.archive).unwrap()).unwrap();
        assert!(archive.entry(SHARED_MODULE.parse().unwrap()).is_none());
        let bytes = archive.read_kind(id, kind).unwrap();
        assert!(bytes.starts_with(b"NCSP"));
        let reference = AssetProductRef::primary(id);
        let (_, refs) = product_validation::decode(reference, kind, &bytes, &[]).unwrap();
        assert!(refs.all().next().is_none());
        let shader = ComputeShaderAsset::from_cooked(&bytes).unwrap();
        assert!(
            product_validation::decode(reference, kind, shader.wgsl().as_bytes(), &[]).is_err()
        );
        assert_eq!(shader.primary_entry().entry_point, "scale");
        assert_eq!(shader.primary_entry().workgroup_size, [8, 2, 1]);
        assert_eq!(shader.primary_entry().bindings[0].group, 1);
        shader
    };
    let first = cook();
    assert!(first.wgsl().contains("0.25"));
    assert_eq!(first.content_hash(), cook().content_hash());
    fs::write(assets.join("tuning.wesl"), GAIN.replace("0.25", "0.75")).unwrap();
    let changed = cook();
    assert_ne!(first.content_hash(), changed.content_hash());
    assert!(changed.wgsl().contains("0.75"));
}
