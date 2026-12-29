use super::*;

#[test]
fn webgpu_core_gi_compute_layouts() {
    use crate::gpu::binding_budget::check_layout;
    check_layout(RADIANCE, &[&radiance_entries()]);
    for output in [5, 6] {
        check_layout(CASCADES, &[&cascade_entries(output)]);
    }
}

#[test]
fn webgpu_core_gi_checks_every_level_and_peak_bytes() {
    let mut gi = GiCapture::default();
    gi.settings.cascade_count = 6;
    let field = [2048, 1152];
    let base = probes(field, 1);
    let core = wgpu::Limits::default();
    let check = |limits: &wgpu::Limits| fits(limits, field, base, &gi);
    assert!(check(&core));
    let mut limits = core.clone();
    limits.max_sampled_textures_per_shader_stage = 14;
    assert!(!check(&limits));
    limits.max_sampled_textures_per_shader_stage = 15;
    assert!(check(&limits));
    limits.max_texture_array_layers = 255;
    assert!(!check(&limits));
    limits = core.clone();
    limits.max_compute_workgroups_per_dimension = 255;
    assert!(!fits(&limits, [128, 128], [64, 64], &gi));
    limits = core.clone();
    limits.max_storage_buffer_binding_size = area(field) * 16 - 1;
    assert!(!check(&limits));
    gi.budget.bytes_per_view = area(field) * 64;
    assert!(!fits(&core, field, base, &gi));
}
