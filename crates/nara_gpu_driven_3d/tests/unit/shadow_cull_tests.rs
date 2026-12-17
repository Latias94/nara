use super::*;
use nara_pbr_shader::binding_budget::assert_webgpu_core;

#[test]
fn webgpu_core_shadow_cull_shader_validates() {
    let entries = assert_webgpu_core("PBR shadow cull", PBR_SHADOW_CULL, false);
    assert_eq!(entries.len(), 3);
    for (name, counts) in entries {
        assert!(counts[2] <= 8, "{name} exceeded storage budget: {counts:?}");
    }
}
