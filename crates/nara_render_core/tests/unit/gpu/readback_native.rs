use super::native::ChannelOrder;

#[test]
fn readback_channel_order_preserves_green_and_alpha() {
    use wgpu::TextureFormat::*;
    let bytes = [1, 2, 3, 4, 5, 6, 7, 8];
    for format in [Rgba8Unorm, Rgba8UnormSrgb] {
        let mut pixels = bytes;
        ChannelOrder::from_format(format)
            .unwrap()
            .into_rgba(&mut pixels);
        assert_eq!(pixels, bytes);
    }
    for format in [Bgra8Unorm, Bgra8UnormSrgb] {
        let mut pixels = bytes;
        ChannelOrder::from_format(format)
            .unwrap()
            .into_rgba(&mut pixels);
        assert_eq!(pixels, [3, 2, 1, 4, 7, 6, 5, 8]);
    }
    assert!(ChannelOrder::from_format(R32Uint).is_err());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn frame_readback_reuses_padded_hdr_and_changes_format_and_extent() {
    use crate::prepare_tests::gpu::shared_gpu;
    let gpu = shared_gpu(None);
    let mut capture = super::FrameReadback::default();
    for (format, width, bytes) in [
        (wgpu::TextureFormat::Rgba16Float, 7, 8),
        (wgpu::TextureFormat::R8Unorm, 7, 1),
        (wgpu::TextureFormat::Rg8Unorm, 131, 2),
    ] {
        let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height: 3,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        for value in [1, 89] {
            let data = vec![value; (width * 3 * bytes) as usize];
            gpu.queue().write_texture(
                texture.as_image_copy(),
                &data,
                wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(width * bytes),
                    ..Default::default()
                },
                texture.size(),
            );
            assert_eq!(
                capture
                    .read_texture(&gpu, &texture, std::time::Duration::from_secs(10))
                    .unwrap(),
                data
            );
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn frame_readback_rgba8_reuses_staging_buffer_and_discards_on_failure() {
    use crate::prepare_tests::gpu::shared_gpu;
    let gpu = shared_gpu(None);
    let mut capture = super::FrameReadback::default();
    assert!(!capture.has_staging_buffer());
    let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 4,
            height: 2,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let timeout = std::time::Duration::from_secs(10);
    capture.read_texture_rgba8(&gpu, &texture, timeout).unwrap();
    let first = capture.staging_buffer().expect("staging buffer cached");
    assert!(capture.has_staging_buffer());
    capture.read_texture_rgba8(&gpu, &texture, timeout).unwrap();
    assert_eq!(capture.staging_buffer(), Some(first));
    // Missing COPY_SRC causes record_reusing to fail and discard the cached staging buffer.
    let invalid = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 4,
            height: 2,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    assert!(capture.read_texture_rgba8(&gpu, &invalid, timeout).is_err());
    assert!(!capture.has_staging_buffer());
}
