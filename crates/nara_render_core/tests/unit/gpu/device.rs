use super::*;
use crate::prepare_tests::{
    gpu::{isolated_gpu, shared_gpu, wait_for_submission},
    gpu_fixtures::lock_error_scopes,
};

#[test]
fn pipeline_layout_counts_shared_dynamic_bindings_once_and_aligns_color_targets() {
    use crate::gpu::PipelineTarget;
    use wgpu::{BindGroupLayoutEntry, BindingType, BufferBindingType, ShaderStages, TextureFormat};
    let shared = BindGroupLayoutEntry {
        binding: 13,
        visibility: ShaderStages::VERTEX_FRAGMENT,
        ty: BindingType::Buffer {
            ty: BufferBindingType::Uniform,
            has_dynamic_offset: true,
            min_binding_size: None,
        },
        count: None,
    };
    let req = PipelineTarget::Raster {
        colors: &[TextureFormat::R8Unorm, TextureFormat::Rgba16Float],
        depth: Some(TextureFormat::Depth32Float),
        samples: 4,
        vertex_buffers: 2,
    }
    .requirements(&[&[], &[shared]]);
    assert_eq!(req.bind_groups, 2);
    assert_eq!(req.max_binding_index, Some(13));
    assert_eq!(req.dynamic_uniform_buffers, 1);
    assert_eq!(req.fragment.uniform_buffers, 1);
    assert_eq!(req.vertex.uniform_buffers, 1);
    assert_eq!(req.vertex_buffers, 2);
    assert_eq!(req.color_attachments, 2);
    assert_eq!(req.color_bytes_per_sample, 10);
}

#[test]
fn browser_preserves_supported_requirements_and_rejects_unavailable_ones() {
    use wgpu::{Features, Limits};

    let mut requirements = GpuDeviceRequirements {
        required_features: Features::TIMESTAMP_QUERY,
        ..Default::default()
    };
    let resolve = |requirements: &GpuDeviceRequirements, supported| {
        web_device_features(
            requirements,
            supported,
            &Limits::default(),
            Features::TEXTURE_COMPRESSION_BC | Features::TIMESTAMP_QUERY_INSIDE_ENCODERS,
        )
    };
    assert!(matches!(
        resolve(&requirements, Features::empty()),
        Err(WgpuRenderError::Device(error)) if error.contains("TIMESTAMP_QUERY")
    ));
    let supported = Features::TIMESTAMP_QUERY | Features::TIMESTAMP_QUERY_INSIDE_ENCODERS;
    assert_eq!(
        resolve(&requirements, supported).unwrap(),
        Features::TIMESTAMP_QUERY
    );
    requirements.required_features = Features::IMMEDIATES;
    assert!(matches!(
        resolve(&requirements, Features::IMMEDIATES),
        Err(WgpuRenderError::Device(error)) if error.contains("IMMEDIATES")
    ));
    requirements.required_features = Features::empty();
    requirements.required_limits.max_bind_groups += 1;
    assert!(matches!(
        resolve(&requirements, Features::empty()),
        Err(WgpuRenderError::Device(error)) if error.contains("max_bind_groups")
    ));
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn gpu_env_config_resolves_memory_hints() {
    use wgpu::MemoryHints;

    let saving = GpuEnvConfig {
        memory_saving: true,
        ..Default::default()
    };
    assert!(matches!(
        saving.resolve_memory_hints(MemoryHints::Performance),
        MemoryHints::MemoryUsage
    ));
    assert!(matches!(
        saving.resolve_memory_hints(MemoryHints::MemoryUsage),
        MemoryHints::MemoryUsage
    ));
    assert!(matches!(
        saving.resolve_memory_hints(MemoryHints::Manual {
            suballocated_device_memory_block_size: 1..2,
        }),
        MemoryHints::Manual {
            suballocated_device_memory_block_size,
        } if suballocated_device_memory_block_size == (1..2)
    ));
    assert!(matches!(
        GpuEnvConfig::default().resolve_memory_hints(MemoryHints::Performance),
        MemoryHints::Performance
    ));
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn gpu_env_config_parses_flags_without_mutating_process_environment() {
    use std::env::VarError;

    for name in [
        "NARA_WGPU_FORCE_FALLBACK",
        "NARA_WGPU_MEMORY_SAVING",
        "NARA_WGPU_FORCE_NO_COMPUTE",
    ] {
        assert!(!parse_env_flag(name, Err(&VarError::NotPresent)).unwrap());
        assert!(!parse_env_flag(name, Ok("0")).unwrap());
        assert!(parse_env_flag(name, Ok("1")).unwrap());
        for value in ["", "true", "2", " 1", "1 "] {
            assert!(matches!(
                parse_env_flag(name, Ok(value)),
                Err(WgpuRenderError::Device(message))
                    if message == format!("{name} must be either 0 or 1")
            ));
        }
        let error = VarError::NotUnicode("invalid".into());
        assert!(matches!(
            parse_env_flag(name, Err(&error)),
            Err(WgpuRenderError::Device(message))
                if message == format!("{name} must be either 0 or 1")
        ));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn independent_instances_have_distinct_bindings_and_reject_old_map_buffers() {
    let first = isolated_gpu(None, Default::default());
    let second = shared_gpu(None);
    assert!(!Arc::ptr_eq(&first.binding, &second.binding));
    assert!(!std::ptr::eq(first.callbacks(), second.callbacks()));
    assert!(second.epoch() > first.epoch());
    assert!(Arc::ptr_eq(&first.binding, &first.clone().binding));
    let stale = first.create_map_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 4,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let ticket = second.submit([], &[]).unwrap();
    assert!(matches!(
        second.map_buffer(&ticket, &stale, wgpu::MapMode::Read),
        Err(WgpuRenderError::StaleSubmission)
    ));
    first.retire().unwrap();
    assert!(second.submit([], &[]).is_ok());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn rejected_submit_surfaces_under_a_caller_scope_and_leaves_no_ticket_hole() {
    let _scopes = lock_error_scopes();
    let gpu = shared_gpu(None);
    let buffer = gpu.create_map_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 4,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let outer = gpu.device().push_error_scope(wgpu::ErrorFilter::Validation);
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    encoder.clear_buffer(buffer.buffer(), 0, None);
    let commands = encoder.finish();
    buffer.buffer().destroy();
    assert!(matches!(
        gpu.submit([commands], &[]),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(pollster::block_on(outer.pop()).is_none());
    assert!(!gpu.callbacks().has_pending_work());
    let owner = gpu.owner().unwrap();
    let (next, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    drop(owner);
    wait_for_submission(&gpu, &next, std::time::Duration::from_secs(2));
}

#[test]
fn adapter_preference_respects_wgpu_power_pref_and_fallback() {
    use wgpu::PowerPreference as P;
    // Environment changes in the parent would race other adapter requests.
    const CHILD: &str = "NARA_TEST_POWER_PREFERENCE";
    if std::env::var_os(CHILD).is_some() {
        let expected = match std::env::var("WGPU_POWER_PREF").as_deref() {
            Ok("low") => P::LowPower,
            Ok("none") => P::None,
            _ => P::HighPerformance,
        };
        assert_eq!(power_preference(false), expected);
        assert_eq!(power_preference(true), P::None);
        return;
    }
    for preference in [None, Some("low"), Some("none"), Some("high")] {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.arg("adapter_preference_respects_wgpu_power_pref_and_fallback")
            .env(CHILD, "1")
            .env_remove("WGPU_POWER_PREF");
        if let Some(value) = preference {
            cmd.env("WGPU_POWER_PREF", value);
        }
        assert!(cmd.status().unwrap().success());
    }
}

#[test]
fn multi_draw_indirect_count_guard_disables_mesa_lavapipe_only() {
    assert!(!supports_safe_multi_draw_indirect_count(&adapter(
        wgpu::Backend::Vulkan,
        wgpu::DeviceType::Cpu,
        "llvmpipe",
        "llvmpipe (LLVM 19.1.1, 256 bits)",
    )));
    assert!(!supports_safe_multi_draw_indirect_count(&adapter(
        wgpu::Backend::Vulkan,
        wgpu::DeviceType::Cpu,
        "lavapipe",
        "Mesa CPU",
    )));
    assert!(supports_safe_multi_draw_indirect_count(&adapter(
        wgpu::Backend::Vulkan,
        wgpu::DeviceType::DiscreteGpu,
        "NVIDIA",
        "NVIDIA GeForce RTX 4090",
    )));
    assert!(supports_safe_multi_draw_indirect_count(&adapter(
        wgpu::Backend::Dx12,
        wgpu::DeviceType::Cpu,
        "",
        "Microsoft Basic Render Driver",
    )));
    assert!(supports_safe_multi_draw_indirect_count(&adapter(
        wgpu::Backend::Vulkan,
        wgpu::DeviceType::Cpu,
        "SwiftShader driver",
        "SwiftShader Device",
    )));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn foreign_boundary_cannot_drain_or_change_another_hub() {
    let first = isolated_gpu(None, Default::default());
    let second = isolated_gpu(None, Default::default());
    let same_epoch = GpuCallbackHub::new(first.epoch());
    for foreign in [second.callbacks(), &same_epoch] {
        let owner = foreign.owner().unwrap();
        let ticket = owner.reserve_submission(Vec::new()).unwrap();
        foreign.ingress.enqueue(GpuEvent::Verified(ticket.ticket()));
        for result in [
            first.collect(&owner),
            first.check_device_health(&owner),
            first.poll_owned(&owner).map(drop),
        ] {
            assert!(
                matches!(result, Err(WgpuRenderError::Validation(message)) if message.contains("callback hub"))
            );
            assert!(foreign.has_pending_work());
            assert_eq!(foreign.completed_serial(), 0);
            owner.check_live().unwrap();
        }
        owner.collect().unwrap();
        assert!(!foreign.has_pending_work());
    }
    first.collect(&first.owner().unwrap()).unwrap();
}

#[test]
fn feature_tier_requires_all_compute_prerequisites_and_obeys_ceiling() {
    use GpuFeatureTier::*;
    let flags = wgpu::DownlevelFlags::COMPUTE_SHADERS;
    let limits = wgpu::Limits::default();
    let derive = |flags, limits: &wgpu::Limits, cap| {
        GpuCapabilitiesSummary::derive(
            flags,
            limits,
            wgpu::Features::TIMESTAMP_QUERY,
            false,
            true,
            cap,
        )
    };
    let full = derive(flags, &limits, None);
    assert_eq!(full.tier, FullCompute);
    assert!(
        full.compute_shaders
            && full.storage_buffers
            && full.storage_textures
            && full.msaa_4x
            && full.timestamp_queries
    );
    for summary in [
        derive(flags, &limits, Some(DownlevelNoCompute)),
        derive(wgpu::DownlevelFlags::empty(), &limits, Some(FullCompute)),
        derive(
            flags,
            &wgpu::Limits {
                max_compute_invocations_per_workgroup: 0,
                ..Default::default()
            },
            None,
        ),
        derive(
            flags,
            &wgpu::Limits {
                max_storage_buffers_per_shader_stage: 0,
                ..Default::default()
            },
            None,
        ),
    ] {
        assert!(!summary.compute_shaders);
        assert_eq!(summary.tier, DownlevelNoCompute);
    }
}

#[test]
fn compute_storage_texture_budget_respects_device_limits_and_tier() {
    for count in 0..=2 {
        for cap in [None, Some(GpuFeatureTier::DownlevelNoCompute)] {
            let caps = GpuCapabilitiesSummary::derive(
                wgpu::DownlevelFlags::COMPUTE_SHADERS,
                &wgpu::Limits {
                    max_storage_textures_per_shader_stage: count,
                    ..Default::default()
                },
                wgpu::Features::empty(),
                false,
                false,
                cap,
            );
            assert_eq!(
                caps.supports_compute_storage_textures(),
                cap.is_none() && count >= 1
            );
            assert_eq!(
                caps.supports_compute_storage_textures_count(2),
                cap.is_none() && count >= 2
            );
        }
    }
}

#[test]
#[cfg(not(target_family = "wasm"))]
fn install_pipeline_cache_rejects_disabled_wrapper_without_populating_slot() {
    let slot = OnceLock::new();
    let disabled = PersistentPipelineCache::disabled_for_test();
    assert!(disabled.pipeline_cache().is_none());
    assert!(
        !try_store_managed_pipeline_cache(&slot, disabled, PathBuf::from("unused.nplc")),
        "unsupported/disabled PersistentPipelineCache must return false instead of populating OnceLock"
    );
    assert!(
        slot.get().is_none(),
        "OnceLock must remain empty so persistent_pipeline_cache() and pipeline_cache_path() stay None"
    );
}

#[test]
fn platform_limit_profile_promotes_desktop_clamps_dx12_and_preserves_wasm_core() {
    use nara_render_settings::PlatformTier;

    let high_end = wgpu::Limits {
        max_texture_dimension_1d: 32_768,
        max_texture_dimension_2d: 32_768,
        max_texture_array_layers: 4_096,
        max_buffer_size: 4 * 1024 * 1024 * 1024,
        max_storage_buffer_binding_size: 2 * 1024 * 1024 * 1024,
        max_non_sampler_bindings: 1_000_000,
        ..wgpu::Limits::default()
    };
    let flags = wgpu::DownlevelFlags::COMPUTE_SHADERS;

    // Desktop promotion clamped to tested Desktop ceilings + DX12 safety cap <= 65_536.
    for backend in [wgpu::Backend::Vulkan, wgpu::Backend::Dx12] {
        let resolved =
            resolve_device_limits_from_parts(&high_end, flags, backend, PlatformTier::Desktop);
        assert_eq!(resolved.max_texture_dimension_2d, 16_384);
        assert_eq!(resolved.max_texture_array_layers, 2_048);
        assert_eq!(resolved.max_buffer_size, 1024 * 1024 * 1024);
        assert_eq!(resolved.max_storage_buffer_binding_size, 512 * 1024 * 1024);
        assert!(
            resolved.max_non_sampler_bindings
                <= PlatformLimitProfile::DX12_MAX_NON_SAMPLER_BINDINGS
        );
    }

    // Mid-range adapter promotes only up to what the adapter actually supports.
    let mid_range = wgpu::Limits {
        max_texture_dimension_2d: 12_288,
        max_texture_array_layers: 1_024,
        max_buffer_size: 512 * 1024 * 1024,
        max_storage_buffer_binding_size: 256 * 1024 * 1024,
        max_non_sampler_bindings: 32_768,
        ..wgpu::Limits::default()
    };
    let resolved_mid = resolve_device_limits_from_parts(
        &mid_range,
        flags,
        wgpu::Backend::Dx12,
        PlatformTier::Desktop,
    );
    assert_eq!(resolved_mid.max_texture_dimension_2d, 12_288);
    assert_eq!(resolved_mid.max_texture_array_layers, 1_024);
    assert_eq!(resolved_mid.max_buffer_size, 512 * 1024 * 1024);
    assert_eq!(
        resolved_mid.max_storage_buffer_binding_size,
        256 * 1024 * 1024
    );
    assert_eq!(resolved_mid.max_non_sampler_bindings, 32_768);

    // Wasm tiers remain strictly WebGPU Core and default to MemoryUsage allocator hints.
    for tier in [PlatformTier::WasmStandard, PlatformTier::WasmConstrained] {
        let wasm =
            resolve_device_limits_from_parts(&high_end, flags, wgpu::Backend::BrowserWebGpu, tier);
        assert_eq!(wasm, wgpu::Limits::default());
        assert!(matches!(
            default_memory_hints_for_tier(tier),
            wgpu::MemoryHints::MemoryUsage
        ));
    }
    assert!(matches!(
        default_memory_hints_for_tier(PlatformTier::Desktop),
        wgpu::MemoryHints::Performance
    ));

    // Downlevel adapter without compute degrades gracefully without requesting WebGPU Core compute.
    let downlevel = resolve_device_limits_from_parts(
        &wgpu::Limits::downlevel_webgl2_defaults(),
        wgpu::DownlevelFlags::empty(),
        wgpu::Backend::Gl,
        PlatformTier::Desktop,
    );
    assert_eq!(downlevel.max_compute_invocations_per_workgroup, 0);
}
fn adapter(
    backend: wgpu::Backend,
    device_type: wgpu::DeviceType,
    driver: &str,
    name: &str,
) -> wgpu::AdapterInfo {
    wgpu::AdapterInfo {
        name: name.into(),
        vendor: 0,
        device: 0,
        device_type,
        device_pci_bus_id: String::new(),
        driver: driver.into(),
        driver_info: String::new(),
        backend,
        subgroup_min_size: 0,
        subgroup_max_size: 0,
        transient_saves_memory: None,
        limit_bucket: None,
    }
}

#[test]
fn material_submission_is_orthogonal_and_bounded() {
    use wgpu::{Backend, DeviceType, DownlevelFlags, Features as F, Limits};
    let arrays = submission::array_features();
    let all = arrays | F::INDIRECT_FIRST_INSTANCE | F::MULTI_DRAW_INDIRECT_COUNT;
    let compute = DownlevelFlags::COMPUTE_SHADERS;
    let negotiate = |info: &wgpu::AdapterInfo, supported, samplers, flags, disabled, custom| {
        let available = Limits {
            max_binding_array_elements_per_shader_stage: 8192,
            max_binding_array_sampler_elements_per_shader_stage: samplers,
            ..Default::default()
        };
        let mut limits = resolve_device_limits_from_parts(
            &available,
            flags,
            info.backend,
            PlatformTier::Desktop,
        );
        limits.max_binding_array_elements_per_shader_stage = custom;
        let features = submission::negotiate_native_material_submission(
            info,
            supported,
            &available,
            flags,
            disabled,
            F::TIMESTAMP_QUERY,
            &mut limits,
        );
        assert!(features.contains(F::TIMESTAMP_QUERY));
        if info.backend == Backend::Dx12 {
            assert!(limits.max_non_sampler_bindings <= 65536);
        }
        limits.check_limits_with_fail_fn(&available, false, |name, req, avail| {
            panic!("{name} {req} > {avail}")
        });
        let caps = MaterialSubmissionCaps::capture(
            features,
            &limits,
            info.transient_saves_memory == Some(true),
        );
        assert_eq!(
            limits.max_binding_array_elements_per_shader_stage,
            caps.max_texture_binding_array_elements
        );
        assert_eq!(
            limits.max_binding_array_sampler_elements_per_shader_stage,
            caps.max_sampler_binding_array_elements
        );
        assert_eq!(
            features & arrays,
            if caps.supports_bindless_materials() {
                arrays
            } else {
                F::empty()
            }
        );
        caps
    };
    let mut metal = adapter(Backend::Metal, DeviceType::IntegratedGpu, "", "");
    metal.transient_saves_memory = Some(true);
    let caps = negotiate(
        &metal,
        all - F::MULTI_DRAW_INDIRECT_COUNT,
        128,
        compute,
        false,
        0,
    );
    assert!(caps.supports_bindless_materials() && caps.supports_shared_indirect_stream());
    assert!(caps.transient_saves_memory && !caps.supports_native_mdi_count());
    for backend in [Backend::Vulkan, Backend::Dx12] {
        let gpu = adapter(backend, DeviceType::DiscreteGpu, "", "");
        let caps = negotiate(&gpu, all, 2048, compute, false, 0);
        assert!(
            caps.supports_bindless_materials()
                && caps.supports_shared_indirect_stream()
                && caps.supports_native_mdi_count()
        );
        assert_eq!(caps.max_texture_binding_array_elements, 4096);
        assert_eq!(caps.max_sampler_binding_array_elements, 16);
        assert_eq!(
            negotiate(&gpu, all, 16, compute, false, 5000).max_texture_binding_array_elements,
            5000
        );
        for (features, samplers) in [(all - F::PARTIALLY_BOUND_BINDING_ARRAY, 16), (all, 15)] {
            let caps = negotiate(&gpu, features, samplers, compute, false, 0);
            assert!(!caps.supports_bindless_materials() && caps.supports_native_mdi_count());
        }
        for (flags, disabled) in [(DownlevelFlags::empty(), false), (compute, true)] {
            assert_eq!(
                negotiate(&gpu, all, 16, flags, disabled, 0),
                MaterialSubmissionCaps::default()
            );
        }
    }
    let cpu = adapter(Backend::Vulkan, DeviceType::Cpu, "lavapipe", "");
    let caps = negotiate(&cpu, all, 16, compute, false, 0);
    assert!(!caps.supports_native_mdi_count() && caps.supports_shared_indirect_stream());
    let mut web = GpuDeviceRequirements::default();
    assert_eq!(
        web_device_features(&web, all, &Limits::default(), all).unwrap(),
        F::empty()
    );
    web.required_features = F::INDIRECT_FIRST_INSTANCE;
    assert!(web_device_features(&web, all, &Limits::default(), all).is_err());
}

#[test]
fn force_tier_only_accepts_auto_or_one() {
    assert!(!parse_force_tier(Err(&std::env::VarError::NotPresent)).unwrap());
    assert!(!parse_force_tier(Ok("auto")).unwrap());
    assert!(parse_force_tier(Ok("1")).unwrap());
    for value in ["2", "0", "", " 1"] {
        assert!(
            matches!(parse_force_tier(Ok(value)), Err(WgpuRenderError::Device(message)) if message == "NARA_WGPU_FORCE_TIER must be 1 or unset")
        );
    }
}

#[test]
fn synthetic_adapter_matrix_admits_exact_stage_layouts() {
    use crate::gpu::{
        PipelineRequirementViolation, PipelineRequirements, PipelineStage, StageLimit,
        StageRequirements,
    };
    use GpuShaderContract::*;
    use wgpu::{Backend, DownlevelFlags as Flags, Limits};
    for (name, buffers, storage, sampled, mrt, expected) in crate::gpu::adapter_matrix::ADAPTERS {
        let available = Limits {
            max_storage_buffers_per_shader_stage: buffers,
            max_storage_textures_per_shader_stage: storage,
            max_sampled_textures_per_shader_stage: sampled,
            max_color_attachments: mrt,
            ..Default::default()
        };
        let flags = Flags::all();
        let limits = resolve_device_limits_from_parts(
            &available,
            flags,
            Backend::Vulkan,
            PlatformTier::Desktop,
        );
        assert!(limits.check_limits(&available), "{name}");
        assert_eq!(
            limits.max_storage_buffers_per_shader_stage, buffers,
            "{name}"
        );
        assert_eq!(
            limits.max_storage_textures_per_shader_stage, storage,
            "{name}"
        );
        assert_eq!(
            limits.max_sampled_textures_per_shader_stage, sampled,
            "{name}"
        );
        assert_eq!(limits.max_color_attachments, mrt, "{name}");
        let caps = GpuCapabilitiesSummary::derive(
            flags,
            &limits,
            wgpu::Features::empty(),
            false,
            true,
            None,
        );
        assert_eq!(caps.contract(), expected, "{name}");
        let strict = resolve_device_limits_for_contract(
            &available,
            flags,
            Backend::Vulkan,
            PortableWebGpu,
            true,
        );
        if expected == Restricted {
            assert!(
                matches!(strict, Err(WgpuRenderError::Device(message)) if message.contains("max_storage_buffers_per_shader_stage") && message.contains("max_color_attachments") && message.contains("max_storage_textures_per_shader_stage")),
                "{name}"
            );
        } else {
            assert_eq!(strict.unwrap(), Limits::default());
        }
        for required in [0, 3, 4, 7, 8] {
            let layout = PipelineRequirements {
                fragment: StageRequirements {
                    storage_buffers: required,
                    sampled_textures: if required >= 7 { 14 } else { 4 },
                    samplers: 2,
                    uniform_buffers: 1,
                    ..Default::default()
                },
                bind_groups: 4,
                color_attachments: 1,
                color_bytes_per_sample: 8,
                ..Default::default()
            };
            let result = layout.check_against_device(&limits, flags, wgpu::Features::empty());
            if required <= buffers {
                result.unwrap();
            } else {
                let Err(PipelineRequirementViolation::Stage(PipelineStage::Fragment, error)) =
                    result
                else {
                    panic!("{name}: {result:?}")
                };
                assert_eq!(
                    (error.limit, error.required, error.available),
                    (StageLimit::StorageBuffers, required, buffers)
                );
            }
        }
        let excess = PipelineRequirements {
            color_attachments: mrt + 1,
            ..Default::default()
        };
        assert!(matches!(
            excess.check_against_device(&limits, flags, wgpu::Features::empty()),
            Err(PipelineRequirementViolation::ColorAttachments { .. })
        ));
    }
}

#[test]
fn stage_flags_and_non_binding_limits_are_independent() {
    use crate::gpu::{PipelineRequirementViolation as Error, PipelineRequirements};
    use wgpu::{Backend, DownlevelFlags as Flags, Limits};
    for (flag, error) in [
        (Flags::VERTEX_STORAGE, Error::VertexStorage),
        (Flags::FRAGMENT_STORAGE, Error::FragmentStorage),
        (Flags::COMPUTE_SHADERS, Error::Compute),
    ] {
        let flags = Flags::all() - flag;
        let layout = PipelineRequirements {
            requires_vertex_storage: true,
            requires_fragment_storage: true,
            requires_compute: true,
            ..Default::default()
        };
        assert_eq!(
            layout.check_against_device(&Limits::default(), flags, wgpu::Features::empty()),
            Err(error)
        );
        assert!(
            resolve_device_limits_for_contract(
                &Limits::default(),
                flags,
                Backend::Vulkan,
                GpuShaderContract::PortableWebGpu,
                true
            )
            .is_err()
        );
    }
    for dimension in [2048, 4096, 8192, 16384] {
        let available = Limits {
            max_texture_dimension_2d: dimension,
            max_samplers_per_shader_stage: 7,
            max_uniform_buffers_per_shader_stage: 6,
            max_compute_workgroup_size_x: 64,
            max_compute_workgroups_per_dimension: 1024,
            max_dynamic_storage_buffers_per_pipeline_layout: 1,
            max_buffer_size: 64 << 20,
            max_storage_buffer_binding_size: 32 << 20,
            min_uniform_buffer_offset_alignment: 512,
            max_color_attachment_bytes_per_sample: 16,
            ..Default::default()
        };
        for tier in [PlatformTier::Desktop, PlatformTier::WasmStandard] {
            let limits =
                resolve_device_limits_from_parts(&available, Flags::all(), Backend::Vulkan, tier);
            assert!(limits.check_limits(&available));
            assert_eq!(
                limits.max_texture_dimension_2d,
                dimension.min(PlatformLimitProfile::for_tier(tier).max_texture_dimension_2d)
            );
        }
    }
}

#[test]
fn msaa_color_requires_resolve_while_depth_only_needs_samples() {
    use wgpu::{TextureFormat as F, TextureFormatFeatureFlags as Flags};
    let samples = Flags::MULTISAMPLE_X4;
    assert!(!supports_sample_count(4, F::Rgba16Float, samples));
    assert!(supports_sample_count(4, F::Depth32Float, samples));
    assert!(supports_sample_count(
        4,
        F::Rgba16Float,
        samples | Flags::MULTISAMPLE_RESOLVE
    ));
    assert!(!supports_sample_count(
        4,
        F::Rgba16Float,
        Flags::MULTISAMPLE_RESOLVE
    ));
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[test]
fn budget_recommendation_and_customization_use_opened_device_facts() {
    use crate::gpu::RenderBudgetPreset::*;
    use wgpu::{Backend, DeviceType};
    let mut facts = AdapterFacts {
        info: adapter(Backend::BrowserWebGpu, DeviceType::DiscreteGpu, "", ""),
        limits: Default::default(),
        features: Default::default(),
        downlevel: Default::default(),
        transient_saves_memory: true,
        contract: GpuShaderContract::PortableWebGpu,
    };
    assert_eq!(recommended_budget_preset(&facts), BalancedUma);
    facts.info.backend = Backend::Vulkan;
    assert_eq!(recommended_budget_preset(&facts), Desktop);
    facts.info.device_type = DeviceType::IntegratedGpu;
    assert_eq!(recommended_budget_preset(&facts), BalancedUma);
    facts.info.device_type = DeviceType::Other;
    assert_eq!(recommended_budget_preset(&facts), CompactTbdr);
    let hook = RenderConfigCustomizer(Arc::new(|facts, config| {
        assert_eq!(facts.contract, GpuShaderContract::PortableWebGpu);
        config.memory.max_total_ui_atlas_bytes = Some(42);
        config.quality = nara_render_settings::RenderQualityTier::Ultra;
    }));
    let config = facts.resolve_config(Some(&hook));
    assert_eq!(config.memory.max_total_ui_atlas_bytes, Some(42));
    assert_eq!(
        config.quality,
        nara_render_settings::RenderQualityTier::Ultra
    );
}

#[test]
fn native_shader_f16_is_explicit_and_requires_adapter_support() {
    use wgpu::{Backend, DeviceType, Features as F, Limits};
    let info = adapter(Backend::Vulkan, DeviceType::DiscreteGpu, "", "");
    let limits = Limits::default();
    let mut req = GpuDeviceRequirements::default();
    assert!(
        !req.supported_optional_features(F::SHADER_F16)
            .contains(F::SHADER_F16)
    );
    req.optional_features.insert(F::SHADER_F16);
    assert_eq!(
        req.supported_optional_features(F::SHADER_F16),
        F::SHADER_F16
    );
    assert!(req.supported_optional_features(F::empty()).is_empty());
    req.required_features = F::SHADER_F16;
    assert!(validate_native_request(&info, req.required_features, F::empty(), &limits).is_err());
    validate_native_request(&info, req.required_features, F::SHADER_F16, &limits).unwrap();
    for groups in 5..=8 {
        let wide = Limits {
            max_bind_groups: groups,
            ..Default::default()
        };
        assert_eq!(
            effective_contract(&wide, wgpu::DownlevelFlags::all()),
            GpuShaderContract::Native
        );
    }
}

#[test]
fn mandatory_features_survive_disabled_native_submission_or_fail_explicitly() {
    use wgpu::{Backend, DeviceType, Features as F, Limits};
    let info = adapter(Backend::Vulkan, DeviceType::DiscreteGpu, "", "");
    let requirements = GpuDeviceRequirements {
        required_features: F::INDIRECT_FIRST_INSTANCE | F::TEXTURE_BINDING_ARRAY,
        ..Default::default()
    };
    let required = requirements.required_features;
    let available = Limits::default();
    let mut limits = available.clone();
    assert!(validate_native_request(&info, required, F::empty(), &limits).is_err());
    validate_native_request(&info, required, required, &limits).unwrap();
    let negotiated = submission::negotiate_native_material_submission(
        &info,
        requirements.optional_features & required,
        &available,
        wgpu::DownlevelFlags::all(),
        true,
        required,
        &mut limits,
    );
    assert_eq!(negotiated, required);
    let cpu = adapter(Backend::Vulkan, DeviceType::Cpu, "lavapipe", "");
    assert!(
        validate_native_request(&cpu, F::MULTI_DRAW_INDIRECT_COUNT, F::all(), &limits).is_err()
    );
}

#[test]
fn writable_storage_requires_stage_support_and_shares_the_read_limit() {
    use crate::gpu::{
        PipelineRequirementViolation as Error, PipelineRequirements, StageLimit, StageRequirements,
    };
    use wgpu::{DownlevelFlags as Flags, Features, Limits};
    let limits = Limits::default();
    let flags = Flags::all() - Flags::FRAGMENT_WRITABLE_STORAGE;
    let read = StageRequirements {
        storage_buffers: 1,
        storage_textures: 1,
        ..Default::default()
    };
    let mut layout = PipelineRequirements {
        vertex: read,
        fragment: read,
        ..Default::default()
    };
    layout
        .check_against_device(&limits, flags, Features::empty())
        .unwrap();
    assert!(
        matches!(validate_core(&limits, flags), Err(WgpuRenderError::Device(reason)) if reason.contains("FRAGMENT_WRITABLE_STORAGE"))
    );
    for (buffers, textures) in [(1, 0), (0, 1)] {
        let write = StageRequirements {
            writable_storage_buffers: buffers,
            writable_storage_textures: textures,
            ..read
        };
        layout.fragment = write;
        assert_eq!(
            layout.check_against_device(&limits, flags, Features::empty()),
            Err(Error::FragmentWritableStorage)
        );
        layout.vertex = write;
        assert_eq!(
            layout.check_against_device(&limits, Flags::all(), Features::empty()),
            Err(Error::VertexWritableStorage)
        );
        layout
            .check_against_device(&limits, Flags::all(), Features::VERTEX_WRITABLE_STORAGE)
            .unwrap();
        layout.vertex = read;
    }
    layout.fragment.storage_textures = limits.max_storage_textures_per_shader_stage;
    assert!(
        matches!(layout.check_against_device(&limits, Flags::all(), Features::empty()), Err(Error::Stage(_, err)) if err.limit == StageLimit::StorageTextures)
    );
}

#[test]
fn layout_limits_count_shared_bindings_once_and_bound_sparse_indices() {
    use crate::gpu::{
        PipelineRequirementViolation as Error, PipelineRequirements, StageRequirements,
    };
    let limits = wgpu::Limits {
        max_dynamic_uniform_buffers_per_pipeline_layout: 1,
        max_dynamic_storage_buffers_per_pipeline_layout: 1,
        max_vertex_buffers: 2,
        max_bind_groups_plus_vertex_buffers: 3,
        max_bindings_per_bind_group: 8,
        ..Default::default()
    };
    let caps = device_capability_limits(
        &limits,
        wgpu::DownlevelFlags::all(),
        wgpu::Features::empty(),
    );
    let shared = StageRequirements {
        uniform_buffers: 1,
        storage_buffers: 1,
        ..Default::default()
    };
    let base = PipelineRequirements {
        vertex: shared,
        fragment: shared,
        bind_groups: 1,
        vertex_buffers: 2,
        dynamic_uniform_buffers: 1,
        dynamic_storage_buffers: 1,
        max_binding_index: Some(7),
        ..Default::default()
    };
    base.check(&caps).unwrap();
    for (layout, error) in [
        (
            PipelineRequirements {
                dynamic_uniform_buffers: 2,
                ..base
            },
            Error::DynamicUniformBuffers {
                required: 2,
                available: 1,
            },
        ),
        (
            PipelineRequirements {
                dynamic_storage_buffers: 2,
                ..base
            },
            Error::DynamicStorageBuffers {
                required: 2,
                available: 1,
            },
        ),
        (
            PipelineRequirements {
                vertex_buffers: 3,
                ..base
            },
            Error::VertexBuffers {
                required: 3,
                available: 2,
            },
        ),
        (
            PipelineRequirements {
                bind_groups: 2,
                ..base
            },
            Error::BindGroupsPlusVertexBuffers {
                required: 4,
                available: 3,
            },
        ),
        (
            PipelineRequirements {
                max_binding_index: Some(8),
                ..base
            },
            Error::BindingIndex {
                index: 8,
                exclusive_limit: 8,
            },
        ),
    ] {
        assert_eq!(layout.check(&caps), Err(error));
    }
}

#[test]
fn generic_optional_features_never_enable_experimental_ray_queries() {
    use wgpu::Features as F;
    let requested = F::EXPERIMENTAL_RAY_QUERY | F::TEXTURE_COMPRESSION_BC | F::TIMESTAMP_QUERY;
    let supported = requested - F::TIMESTAMP_QUERY;
    assert_eq!(
        stable_optional_features(supported, requested),
        F::TEXTURE_COMPRESSION_BC
    );
}

#[test]
fn transient_backing_requires_a_metal_memoryless_guarantee() {
    let mut slot = crate::gpu::PooledTextureDescriptor::target(
        crate::Extent2d::new(8, 8).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    slot.usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TRANSIENT_ATTACHMENT;
    for (backend, hint, bytes) in [
        (wgpu::Backend::Metal, true, 0),
        (wgpu::Backend::Metal, false, 256),
        (wgpu::Backend::Vulkan, true, 256),
    ] {
        let mut info = adapter(backend, wgpu::DeviceType::IntegratedGpu, "", "");
        info.transient_saves_memory = Some(hint);
        assert_eq!(slot.backing_bytes(guarantees_memoryless(&info)), bytes);
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::NOOP;
        descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        let mut gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
        Arc::get_mut(&mut gpu.binding)
            .unwrap()
            .memoryless_attachments = guarantees_memoryless(&info);
        let pool = crate::gpu::TextureCache::with_idle_budget_bytes(256);
        for _ in 0..2 {
            let lease = pool.acquire(&gpu, slot, &mut Default::default()).unwrap();
            assert_eq!(pool.estimated_idle_bytes(), 0);
            #[cfg(feature = "gpu-resource-stats")]
            assert_eq!(pool.tracked_bytes(), (bytes, 0));
            drop(lease);
            assert_eq!(pool.stats().idle, 1);
            assert_eq!(pool.estimated_idle_bytes(), bytes);
        }
        assert_eq!(pool.stats().reused, 1);
        pool.set_idle_budget_bytes(255);
        assert_eq!(pool.stats().idle, usize::from(bytes == 0));
        pool.set_idle_budget_bytes(0);
        assert_eq!((pool.stats().idle, pool.estimated_idle_bytes()), (0, 0));
    }
}

#[test]
fn msaa_obeys_device_format_guarantees_and_usage() {
    use wgpu::{Features, TextureFormat as F};
    let features = Features::empty();
    for format in [
        F::R32Float,
        F::Rgba8Uint,
        F::Rgba8Sint,
        F::Depth32FloatStencil8,
    ] {
        assert!(
            !supports_attachment(
                4,
                features,
                format,
                format.guaranteed_format_features(features)
            ),
            "{format:?}"
        );
    }
    let mut caps = F::Rgba8Unorm.guaranteed_format_features(features);
    assert!(supports_attachment(4, features, F::Rgba8Unorm, caps));
    assert!(!supports_attachment(
        4,
        features,
        F::Depth32FloatStencil8,
        caps
    ));
    caps.allowed_usages
        .remove(wgpu::TextureUsages::RENDER_ATTACHMENT);
    assert!(!supports_attachment(4, features, F::Rgba8Unorm, caps));
}

#[test]
fn compute_dimensions_shared_bytes_and_ray_limits_are_stage_local() {
    use crate::gpu::{
        PipelineRequirementViolation as V, PipelineRequirements as Req, PipelineRequirementsExt,
        PipelineStage, StageLimit,
    };
    use wgpu::{DownlevelFlags, Features, Limits, ShaderStages as S};
    let check = |req: &Req, limits: &Limits| {
        req.check_against_device(limits, DownlevelFlags::all(), Features::empty())
    };
    let compute = Req {
        workgroup_size: Some([8, 8, 1]),
        workgroup_storage_bytes: Some(256),
        ..Default::default()
    };
    for (limits, expected) in [
        (
            Limits {
                max_compute_invocations_per_workgroup: 32,
                ..Default::default()
            },
            V::WorkgroupInvocations {
                required: 64,
                available: 32,
            },
        ),
        (
            Limits {
                max_compute_workgroup_size_y: 4,
                ..Default::default()
            },
            V::WorkgroupAxis {
                axis: 1,
                required: 8,
                available: 4,
            },
        ),
        (
            Limits {
                max_compute_workgroup_storage_size: 128,
                ..Default::default()
            },
            V::WorkgroupStorage {
                required: 256,
                available: 128,
            },
        ),
    ] {
        assert_eq!(check(&compute, &limits), Err(expected));
    }
    let as_entry = wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: S::FRAGMENT,
        ty: wgpu::BindingType::AccelerationStructure {
            vertex_return: false,
        },
        count: None,
    };
    let uniform = wgpu::BindGroupLayoutEntry {
        binding: 1,
        visibility: S::VERTEX,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let mut limits = Limits {
        max_buffers_and_acceleration_structures_per_shader_stage: 1,
        ..Default::default()
    };
    let req = Req::from_bind_group_layouts(&[&[as_entry, uniform]]);
    assert!(
        matches!(check(&req,&limits),Err(V::Stage(PipelineStage::Fragment,e)) if e.limit==StageLimit::AccelerationStructures)
    );
    limits.max_acceleration_structures_per_shader_stage = 1;
    check(&req, &limits).unwrap();
    let both = Req::from_bind_group_layouts(&[&[
        as_entry,
        wgpu::BindGroupLayoutEntry {
            visibility: S::FRAGMENT,
            ..uniform
        },
    ]]);
    assert!(
        matches!(check(&both,&limits),Err(V::Stage(PipelineStage::Fragment,e)) if e.limit==StageLimit::CombinedBuffers)
    );
    let vertex_return = Req::from_bind_group_layouts(&[&[wgpu::BindGroupLayoutEntry {
        ty: wgpu::BindingType::AccelerationStructure {
            vertex_return: true,
        },
        ..as_entry
    }]]);
    assert_eq!(check(&vertex_return, &limits), Err(V::VertexReturn));
}

#[test]
fn texture_capabilities_follow_enabled_wgpu_features() {
    use nara_asset::{TextureCapabilities, TexturePackage, select_compatible_package};
    use wgpu::Features;

    assert_eq!(
        texture_capabilities_from_features(Features::empty()),
        TextureCapabilities::default()
    );
    let mobile = texture_capabilities_from_features(
        Features::TEXTURE_COMPRESSION_ASTC | Features::TEXTURE_COMPRESSION_ETC2,
    );
    assert_eq!(
        mobile,
        TextureCapabilities {
            bc: false,
            astc: true,
            etc2: true,
        }
    );
    let desktop = texture_capabilities_from_features(Features::TEXTURE_COMPRESSION_BC);
    assert_eq!(
        desktop,
        TextureCapabilities {
            bc: true,
            astc: false,
            etc2: false,
        }
    );

    let candidates = [
        TexturePackage {
            required: TextureCapabilities {
                bc: true,
                astc: false,
                etc2: false,
            },
            kind: nara_asset::TexturePackageKind::NpakArchive,
            archive_digest: "11".repeat(32),
            source: "desktop-bc",
        },
        TexturePackage {
            required: TextureCapabilities {
                bc: false,
                astc: true,
                etc2: false,
            },
            kind: nara_asset::TexturePackageKind::NpakArchive,
            archive_digest: "22".repeat(32),
            source: "mobile-astc",
        },
        TexturePackage {
            required: TextureCapabilities::default(),
            kind: nara_asset::TexturePackageKind::NpakArchive,
            archive_digest: "33".repeat(32),
            source: "fallback-rgba8",
        },
    ];
    assert_eq!(
        select_compatible_package(&candidates, desktop).map(|pkg| pkg.source),
        Some("desktop-bc")
    );
    assert_eq!(
        select_compatible_package(&candidates, mobile).map(|pkg| pkg.source),
        Some("mobile-astc")
    );
    assert_eq!(
        select_compatible_package(&candidates, TextureCapabilities::default())
            .map(|pkg| pkg.source),
        Some("fallback-rgba8")
    );
}
