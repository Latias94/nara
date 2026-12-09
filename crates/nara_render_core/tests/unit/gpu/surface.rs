
use super::*;

#[test]
fn selects_supported_presentation_and_uses_an_srgb_render_view() {
    let caps = wgpu::SurfaceCapabilities {
        formats: vec![
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        ],
        present_modes: vec![wgpu::PresentMode::Immediate, wgpu::PresentMode::Fifo],
        ..Default::default()
    };
    let extent = Extent2d::new(320, 180).unwrap();
    for (requested, expected) in [
        (PresentMode::Immediate, wgpu::PresentMode::Immediate),
        (PresentMode::Mailbox, wgpu::PresentMode::Fifo),
        (PresentMode::AutoNoVsync, wgpu::PresentMode::AutoNoVsync),
    ] {
        let config = configuration(&caps, extent, requested, 320, false).unwrap();
        assert_eq!(config.present_mode, expected);
        assert_eq!(config.format, wgpu::TextureFormat::Bgra8Unorm);
        assert_eq!(config.view_formats, [wgpu::TextureFormat::Bgra8UnormSrgb]);
        assert_eq!(config.usage, wgpu::TextureUsages::RENDER_ATTACHMENT);
    }
}

#[test]
fn browser_uses_fifo_and_omits_duplicate_srgb_view_format() {
    let extent = Extent2d::new(320, 180).unwrap();
    for (format, view_formats) in [
        (
            wgpu::TextureFormat::Rgba8Unorm,
            vec![wgpu::TextureFormat::Rgba8UnormSrgb],
        ),
        (wgpu::TextureFormat::Rgba8UnormSrgb, vec![]),
    ] {
        let caps = wgpu::SurfaceCapabilities {
            formats: vec![format],
            present_modes: vec![wgpu::PresentMode::Fifo],
            ..Default::default()
        };
        let config = configuration(&caps, extent, PresentMode::AutoNoVsync, 320, true).unwrap();
        assert_eq!(config.format, format);
        assert_eq!(config.view_formats, view_formats);
        assert_eq!(config.present_mode, wgpu::PresentMode::Fifo);
    }
}

#[test]
fn zero_oversized_and_unsupported_targets_cannot_configure() {
    let caps = wgpu::SurfaceCapabilities {
        formats: vec![wgpu::TextureFormat::Bgra8UnormSrgb],
        present_modes: vec![wgpu::PresentMode::Fifo],
        ..Default::default()
    };
    for extent in [
        Extent2d {
            width: 0,
            height: 1,
        },
        Extent2d {
            width: 1,
            height: 0,
        },
        Extent2d {
            width: 320,
            height: 321,
        },
    ] {
        assert!(configuration(&caps, extent, PresentMode::Fifo, 320, false).is_none());
    }
    let extent = Extent2d::new(320, 180).unwrap();
    assert!(configuration(&Default::default(), extent, PresentMode::Fifo, 320, false).is_none());
}
