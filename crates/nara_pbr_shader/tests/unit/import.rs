use super::*;

#[test]
fn material_3d_import_version_includes_abi_v1_and_the_uniformity_rules() {
    let pre_uniformity = format!(
        "nara.material3d.nm3s.v2.abi{MATERIAL_3D_HOOK_ABI_VERSION}.{}.{}",
        wesl_library_fingerprint_with(NARA_MODULES),
        material_3d_bases_fingerprint(),
    );
    let version = Material3dShaderImporter.version();
    assert!(version.starts_with("nara.material3d.nm3s.v2.abi1."));
    assert_ne!(version, pre_uniformity);
    assert!(version.contains(&format!(".uniformity{UNIFORMITY_RULES_VERSION}.")));
}
