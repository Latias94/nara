#[test]
fn low_light_parameters_sanitize_nonfinite_and_extreme_ev_values() {
    use super::{AutoExposure3d, Extent2d, Params, ViewportRect};

    let viewport = ViewportRect::from_extent(Extent2d::new(16, 8).unwrap()).unwrap();
    let defaults = AutoExposure3d::default();
    for value in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
        let params = Params::new(
            AutoExposure3d {
                low_light_threshold_ev: value,
                low_light_bias_ev: value,
                ..defaults
            },
            viewport,
            value,
        );
        assert_eq!(
            params.low_light_threshold_ev,
            defaults.low_light_threshold_ev
        );
        assert_eq!(params.low_light_bias_ev, defaults.low_light_bias_ev);
        assert_eq!(params.adaptation[2], 0.0);
    }
    let params = Params::new(
        AutoExposure3d {
            low_light_threshold_ev: f32::MAX,
            low_light_bias_ev: f32::MIN,
            ..defaults
        },
        viewport,
        1.0,
    );
    assert_eq!(params.low_light_threshold_ev, 20.0);
    assert_eq!(params.low_light_bias_ev, -20.0);
    assert_eq!(params.adaptation[2], 0.25);

    let params = Params::new(
        AutoExposure3d {
            low_light_threshold_ev: f32::MIN,
            low_light_bias_ev: f32::MAX,
            ..defaults
        },
        viewport,
        0.0,
    );
    assert_eq!(params.low_light_threshold_ev, -20.0);
    assert_eq!(params.low_light_bias_ev, 0.0);
}

#[test]
fn webgpu_core_exposure_layouts_transition_histogram_to_read_only() {
    use naga::{AddressSpace, StorageAccess, valid};
    let source = crate::shader::builtin::AUTO_EXPOSURE();
    let module = naga::front::wgsl::parse_str(source).unwrap();
    let info = valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::empty())
        .validate(&module)
        .unwrap();
    let (build, adapt) = super::layout_entries();
    for (stage, entries) in [build.as_slice(), adapt.as_slice()].into_iter().enumerate() {
        let name = super::ENTRY_POINTS[stage];
        crate::assert_webgpu_core_layout(name, &[entries]);
        let index = module
            .entry_points
            .iter()
            .position(|entry| entry.name == name)
            .unwrap();
        let usage = info.get_entry_point(index);
        let mut active = 0;
        let mut storage = 0;
        for (handle, var) in module.global_variables.iter() {
            let Some(binding) = var.binding else { continue };
            if usage[handle].is_empty() {
                continue;
            }
            active += 1;
            assert_eq!(binding.group, 0);
            let entry = entries
                .iter()
                .find(|e| e.binding == binding.binding)
                .unwrap();
            if let AddressSpace::Storage { access } = var.space {
                storage += 1;
                let wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only },
                    min_binding_size,
                    ..
                } = entry.ty
                else {
                    panic!("missing histogram binding")
                };
                assert_eq!(read_only, stage == 1);
                assert_eq!(min_binding_size.unwrap().get(), super::BIN_COUNT * 4);
                assert_eq!(access.contains(StorageAccess::STORE), !read_only);
                if read_only {
                    assert_eq!(access, StorageAccess::LOAD);
                    assert_eq!(usage[handle], valid::GlobalUse::READ);
                } else {
                    assert!(
                        usage[handle]
                            .intersects(valid::GlobalUse::WRITE | valid::GlobalUse::ATOMIC)
                    );
                }
            }
        }
        assert_eq!(storage, 1);
        assert_eq!(active, entries.len());
    }
}

#[test]
fn exposure_cache_reuses_both_stages_across_uniform_and_history_rotation() {
    use nara_render_core::gpu::{GpuAllocation, ResidencyBindGroupCache};
    let mut cache = ResidencyBindGroupCache::new(super::GROUP_CAPACITY, super::GROUP_TTL);
    let uniforms = [
        GpuAllocation::default(),
        GpuAllocation::default(),
        GpuAllocation::default(),
    ];
    let history = [GpuAllocation::default(), GpuAllocation::default()];
    let hdr = GpuAllocation::default();
    let mut created = 0;
    for frame in 0..24 {
        cache.begin_frame();
        let uniform = uniforms[frame % uniforms.len()].id();
        let build = [uniform, hdr.id()];
        let adapt = [
            uniform,
            history[frame % 2].id(),
            history[(frame + 1) % 2].id(),
        ];
        for (layout, resources) in [build.as_slice(), adapt.as_slice()].into_iter().enumerate() {
            cache.get_or_create_borrowed(
                &layout,
                resources,
                resources.iter().copied().map(Some),
                || created += 1,
            );
        }
        // Three build groups and six uniform/history pairs cover the entire cycle.
        if frame >= 5 {
            assert_eq!(created, 9);
        }
    }
}
