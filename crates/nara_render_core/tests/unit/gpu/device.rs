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
