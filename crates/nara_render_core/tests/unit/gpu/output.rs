
use super::*;
use crate::gpu::{PooledTextureDescriptor, TextureCache, WgpuNativeWorkStats};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn image_output_requires_exactly_one_mip_level() {
    let context = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let cache = TextureCache::default();
    let mut work = WgpuNativeWorkStats::default();
    let extent = Extent2d::new(8, 8).unwrap();
    let descriptor = PooledTextureDescriptor {
        view_dimension: None,
        ..PooledTextureDescriptor::target(extent, WgpuImageOutput::FORMAT)
    };
    let mipped = PooledTextureDescriptor {
        mip_level_count: 2,
        ..descriptor
    };
    let lease = cache.acquire(&context, mipped, &mut work).unwrap();
    assert!(matches!(
        WgpuImageOutput::new(lease),
        Err(WgpuRenderError::InvalidTarget(_))
    ));

    let lease = cache.acquire(&context, descriptor, &mut work).unwrap();
    assert_eq!(WgpuImageOutput::new(lease).unwrap().extent(), extent);
    context.check_signal(&mut 0).unwrap();
}
