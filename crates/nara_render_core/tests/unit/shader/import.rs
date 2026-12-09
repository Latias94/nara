
use super::*;

#[test]
fn material_3d_import_version_includes_the_uniformity_rules() {
    let pre_uniformity = format!(
        "nara.material3d.nm3s.v1.abi{MATERIAL_3D_HOOK_ABI_VERSION}.{}.{}",
        wesl_library_fingerprint(),
        material_3d_bases_fingerprint(),
    );
    let version = Material3dShaderImporter.version();
    assert_ne!(version, pre_uniformity);
    assert!(version.contains(&format!(".uniformity{UNIFORMITY_RULES_VERSION}.")));
}
