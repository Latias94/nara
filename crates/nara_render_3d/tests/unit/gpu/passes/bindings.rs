use nara_render_core::gpu::{GpuAllocation, binding};
use nara_render_host::OffscreenRunner;

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn capture_cache_restarts_both_modes_on_a_domain_change_and_retries() {
    crate::gpu::reflections::capture_cache_restarts_both_modes_on_a_domain_change_and_retries();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn changing_the_seventh_binding_creates_a_distinct_cached_group() {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let device = gpu.device();
    let layout_entries: [_; 7] = std::array::from_fn(|index| {
        buffer_entry::<[f32; 4]>(
            index as u32,
            wgpu::ShaderStages::FRAGMENT,
            wgpu::BufferBindingType::Uniform,
        )
    });
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("test_pass_bind_group_layout"),
        entries: &layout_entries,
    });
    let buffer = |label| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: false,
        })
    };
    let shared = buffer("test_pass_bindings_shared");
    let replacement = buffer("test_pass_bindings_replacement");
    let allocation = GpuAllocation::default();
    let residency = [Some(allocation.id())];
    let mut bindings = PassBindings::default();
    let first: [_; 7] =
        std::array::from_fn(|index| binding(index as u32, shared.as_entire_binding()));
    let mut second = first.clone();
    second[6] = binding(6, replacement.as_entire_binding());
    let mut group = |entries: &[wgpu::BindGroupEntry<'_>]| {
        bindings.group(
            device,
            &layout,
            (BindGroupKind::Other, "test_pass_bindings", entries),
            residency,
        )
    };
    let original = group(&first);
    let changed = group(&second);
    assert_ne!(original, changed);
    assert_eq!(group(&first), original);
    assert_eq!(group(&second), changed);
}
