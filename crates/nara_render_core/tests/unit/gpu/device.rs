use super::*;
use crate::prepare_tests::{
    gpu::{isolated_gpu, shared_gpu, wait_for_submission},
    gpu_fixtures::lock_error_scopes,
};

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
    let adapter = |backend, device_type, driver: &str, name: &str| wgpu::AdapterInfo {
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
    };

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
        GpuCapabilitiesSummary::derive(flags, limits, wgpu::Features::TIMESTAMP_QUERY, true, cap)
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
