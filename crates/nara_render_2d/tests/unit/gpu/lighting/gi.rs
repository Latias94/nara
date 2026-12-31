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

#[test]
fn stock_gi_fits_without_reserving_custom_material_textures() {
    let formats = |f: TextureFormat| f.guaranteed_format_features(wgpu::Features::empty());
    for sampled in 7..=14 {
        let limits = wgpu::Limits {
            max_sampled_textures_per_shader_stage: sampled,
            ..Default::default()
        };
        let caps = nara_render_core::gpu::device_capability_limits(
            &limits,
            wgpu::DownlevelFlags::all(),
            wgpu::Features::empty(),
        );
        assert_eq!(
            LightingTier::select(&limits, &caps, formats),
            LightingTier::Tiled
        );
        assert_eq!(admit(&caps, formats), Ok(()));
        assert!(fits(&limits, [128, 128], [64, 64], &GiCapture::default()));
    }
}

#[test]
fn adr_022_gi_requires_reflected_compute_and_storage_access() {
    use wgpu::{DownlevelFlags, Features};
    let formats = |f: TextureFormat| f.guaranteed_format_features(Features::empty());
    for (name, limits) in crate::gpu::binding_budget::adapters() {
        let mut caps = nara_render_core::gpu::device_capability_limits(
            &limits,
            DownlevelFlags::all(),
            Features::empty(),
        );
        // The solver alone needs two buffers. Its forward receiver also needs tiled lighting.
        assert_eq!(
            admit(&caps, formats).is_ok(),
            limits.max_storage_buffers_per_shader_stage >= 2,
            "{name}"
        );
        caps.per_stage.storage_textures = 0;
        assert_eq!(admit(&caps, formats), Err(Reason::NoCompute));
        caps.per_stage.storage_textures = 1;
        caps.workgroup_invocations = 1;
        assert_eq!(admit(&caps, formats), Err(Reason::NoCompute));
    }
    let caps = nara_render_core::gpu::device_capability_limits(
        &wgpu::Limits::default(),
        DownlevelFlags::all(),
        Features::empty(),
    );
    for usage in [
        TextureUsages::STORAGE_BINDING,
        TextureUsages::TEXTURE_BINDING,
    ] {
        assert_eq!(
            admit(&caps, |f| {
                let mut c = formats(f);
                c.allowed_usages.remove(usage);
                c
            }),
            Err(Reason::FormatUnsupported)
        );
    }
}
