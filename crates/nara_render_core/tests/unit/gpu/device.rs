use super::*;
use crate::gpu::GpuWorkStatus;

fn context() -> GpuContext {
    GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap()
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
#[ignore = "requires a native WGPU adapter"]
fn independent_instances_have_distinct_bindings_and_reject_old_map_buffers() {
    let first = context();
    let second = context();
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
    let gpu = context();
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
    let (next, raw) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    drop(owner);
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: Some(raw),
            timeout: Some(std::time::Duration::from_secs(2)),
        })
        .unwrap();
    gpu.poll().unwrap();
    assert_eq!(next.status(), GpuWorkStatus::Complete);
}
