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
