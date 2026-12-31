use super::*;

#[test]
fn material_3d_import_version_includes_abi_v1_and_the_uniformity_rules() {
    let pre_uniformity = format!(
        "nara.material3d.nm3s.v1.abi{MATERIAL_3D_HOOK_ABI_VERSION}.{}.{}",
        wesl_library_fingerprint_with(NARA_MODULES),
        material_3d_bases_fingerprint(),
    );
    let version = Shader3dImporter.version();
    assert!(version.starts_with("nara.material3d.nm3s.v1.abi1."));
    assert_ne!(version, pre_uniformity);
    assert!(version.contains(&format!(".uniformity{UNIFORMITY_RULES_VERSION}.")));
}

#[test]
fn raw_wgsl_rejects_even_disabled_wesl_features() {
    use nara_asset_core::AssetSourcePath;
    use nara_asset_formats::authoring::AssetMeta;
    let path = AssetSourcePath::new("test.3d.wgsl").unwrap();
    let meta = AssetMeta::from_ron(
        r#"(
        id: "0193a100-1111-7000-8000-000000000077",
        importer: "nara.shader3d",
        settings: (features: {"TINT": false}),
    )"#,
    )
    .unwrap();
    let context = ImportContext::new(&meta, "test").with_source_path(&path);
    let Err(ImportError::Adapter(error)) = Shader3dImporter.import(b"", &context) else {
        panic!("expected a typed importer error")
    };
    assert!(matches!(
        error.downcast_ref::<crate::ShaderCompileError>(),
        Some(crate::ShaderCompileError::WgslFeatures)
    ));
}
