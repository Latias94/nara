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
        (CommandLayout::Raw, 2, 80),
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

#[test]
fn storage_array_layout_matches_every_rust_offset() {
    use std::mem::offset_of;
    let expected = [
        0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 56, 64, 72, 76,
    ];
    assert_eq!(size_of::<DrawTemplate>(), 80);
    assert_eq!(
        [
            offset_of!(DrawTemplate, index_count),
            offset_of!(DrawTemplate, first_index),
            offset_of!(DrawTemplate, base_vertex),
            offset_of!(DrawTemplate, bounds_base),
            offset_of!(DrawTemplate, slot_base),
            offset_of!(DrawTemplate, instance_count),
            offset_of!(DrawTemplate, submesh_count),
            offset_of!(DrawTemplate, view_instance_base),
            offset_of!(DrawTemplate, lod_level),
            offset_of!(DrawTemplate, lod_count),
            offset_of!(DrawTemplate, lod_hysteresis),
            offset_of!(DrawTemplate, lod_transition_width),
            offset_of!(DrawTemplate, lod1_transition),
            offset_of!(DrawTemplate, lod2_transition),
            offset_of!(DrawTemplate, lod3_transition),
            offset_of!(DrawTemplate, max_distance),
            offset_of!(DrawTemplate, surface_index_override)
        ],
        expected
    );
    let module = naga::front::wgsl::parse_str(crate::shader::builtin::culling::PBR_CULL()).unwrap();
    let (_, var) = module
        .global_variables
        .iter()
        .find(|(_, v)| {
            v.binding
                .as_ref()
                .is_some_and(|b| b.group == 0 && b.binding == 2)
        })
        .unwrap();
    let naga::TypeInner::Array { base, stride, .. } = module.types[var.ty].inner else {
        panic!("storage array")
    };
    assert_eq!(stride, 80);
    let naga::TypeInner::Struct { members, span } = &module.types[base].inner else {
        panic!("storage struct")
    };
    assert_eq!(*span, stride);
    assert_eq!(
        members
            .iter()
            .map(|m| m.offset as usize)
            .collect::<Vec<_>>(),
        expected
    );
}
