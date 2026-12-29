use super::*;

#[test]
fn alternating_workloads_preserve_both_cull_buffer_high_water_marks() {
    let fit = |capacity: Capacities, instances, slots, arguments| {
        capacity
            .grow(1 << 20, instances, slots, arguments, CommandLayout::Raw)
            .unwrap()
    };
    let many_instances = fit(Capacities::default(), 1024, 1024, 10);
    let both = fit(many_instances, 10, 30, 1024);
    assert_eq!(both.instances, 1024);
    assert_eq!(both.slots, 1024);
    assert_eq!(both.arguments, 1024);
    assert_eq!(fit(both, 1024, 1024, 10), both);
    assert_eq!(fit(both, 10, 30, 1024), both);
}

#[test]
fn command_capacity_fits_both_templates_and_active_indirect_regions() {
    use crate::gpu::gpu_driven::CullLimits;
    use nara_render_core::gpu::DepthPyramid;
    let limits = wgpu::Limits {
        max_storage_buffer_binding_size: 6400,
        ..Default::default()
    };
    for (layout, regions, max) in [
        (CommandLayout::Raw, 2, 100),
        (CommandLayout::BatchCounts, 4, 80),
        (CommandLayout::RunCounts, 6, 53),
    ] {
        assert_eq!(2 * layout.stride(), regions * ARG_STRIDE);
        let admitted = CullLimits::new(
            &limits,
            wgpu::DownlevelFlags::all(),
            DepthPyramid::USAGE,
            layout,
        )
        .unwrap();
        assert_eq!(admitted.arguments, max as usize);
        let grow =
            |count| Capacities::default().grow(admitted.max_storage_bytes, 1, 1, count, layout);
        assert_eq!(grow(max).unwrap().arguments, u64::from(max));
        assert!(grow(max + 1).is_err());
        assert_eq!(
            grow(32).unwrap().arguments * 2 * layout.stride(),
            64.min(u64::from(max)) * regions * ARG_STRIDE
        );
    }
}

#[test]
fn multi_draw_flag_is_independent_of_hiz_and_lod_history() {
    let viewport =
        ViewportRect::from_extent(nara_render_core::Extent2d::new(16, 16).unwrap()).unwrap();
    for flags in 0..16 {
        let params = Params::new(
            viewport,
            Mat4::IDENTITY,
            ((flags & 1 != 0).then_some(Mat4::IDENTITY), flags & 2 != 0),
            (flags & 4 != 0, flags & 8 != 0),
            Vec3::ZERO,
            0.0,
            (1, 1, 1),
        );
        assert_eq!(params.flags, flags);
    }
    assert_eq!(std::mem::offset_of!(Params, flags), 168);
    assert_eq!(
        crate::shader::builtin::culling::PBR_CULL_COMPACT_MAIN_REFLECTION.bindings[0].kind,
        nara_render_core::ComputeBindingKind::UniformBuffer {
            min_size: size_of::<Params>() as u32
        }
    );
}
