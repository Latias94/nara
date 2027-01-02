use nara_render_core::gpu::{GpuAllocation, GpuContext};

use super::Groups;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn ddgi_bindings_prune_retired_texture_residency() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let device = gpu.device();
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = texture.create_view(&Default::default());
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &[],
    });
    let create = || {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &layout,
            entries: &[],
        })
    };
    let retired = GpuAllocation::default();
    let live = GpuAllocation::default();
    let mut groups = Groups::default();
    groups.get([(&view, Some(retired.id())); 7], create);
    let active = groups.get([(&view, Some(live.id())); 7], create);
    groups.prune();
    assert_eq!(groups.0.len(), 2);
    drop(retired);
    groups.prune();
    assert_eq!(groups.0.len(), 1);
    assert_eq!(
        groups.get([(&view, Some(live.id())); 7], || panic!(
            "live binding was evicted"
        )),
        active
    );
}
