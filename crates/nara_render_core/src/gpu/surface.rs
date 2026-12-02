use nara_window::{
    PresentMode, WindowId,
    backend::{BackendWindowHandles, WindowSurfaceLease, WindowTargetError},
};

use crate::Extent2d;

use super::GpuContext;

#[derive(Debug, thiserror::Error)]
pub enum SurfaceError {
    #[error(transparent)]
    Target(#[from] WindowTargetError),
    #[error("could not create the WGPU surface: {0}")]
    Create(#[from] wgpu::CreateSurfaceError),
    #[error("the WGPU surface does not support the requested extent or format")]
    Unsupported,
    #[error("WGPU could not validate surface acquisition")]
    Validation,
}

pub struct DesktopSurface {
    pub window: WindowId,
    handle: wgpu::Surface<'static>,
    lease: WindowSurfaceLease,
    configured: Option<ConfiguredSurface>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConfiguredSurface {
    extent: Extent2d,
    requested: PresentMode,
    format: wgpu::TextureFormat,
    present_mode: wgpu::PresentMode,
}

pub enum SurfaceAcquisition<'surface> {
    Ready(SurfaceFrame<'surface>),
    Retry,
    Occluded,
    Reconfigure,
    Lost,
}

/// A drawable frame that keeps its surface borrowed through presentation or discard.
pub struct SurfaceFrame<'surface> {
    texture: wgpu::SurfaceTexture,
    configured: ConfiguredSurface,
    _surface: &'surface wgpu::Surface<'static>,
}

impl SurfaceFrame<'_> {
    pub fn format(&self) -> wgpu::TextureFormat {
        self.configured.format
    }

    pub fn present_mode(&self) -> wgpu::PresentMode {
        self.configured.present_mode
    }

    pub fn extent(&self) -> Extent2d {
        let size = self.texture.texture.size();
        Extent2d {
            width: size.width,
            height: size.height,
        }
    }

    pub fn create_view(&self) -> wgpu::TextureView {
        self.texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor {
                format: Some(self.format()),
                ..Default::default()
            })
    }

    pub fn present(self, queue: &wgpu::Queue) {
        queue.present(self.texture);
    }
}

impl DesktopSurface {
    pub fn new(
        instance: &wgpu::Instance,
        handles: &BackendWindowHandles,
        window: WindowId,
    ) -> Result<Self, SurfaceError> {
        let (source, lease) = handles.acquire_surface(window)?.into_parts();
        Ok(Self {
            window,
            handle: instance.create_surface(source)?,
            lease,
            configured: None,
        })
    }

    pub fn generation(&self) -> u64 {
        self.lease.surface_generation()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn compatible_surface(&self) -> &wgpu::Surface<'static> {
        &self.handle
    }

    pub fn configure(
        &mut self,
        context: &GpuContext,
        extent: Extent2d,
        requested: PresentMode,
    ) -> Result<bool, SurfaceError> {
        if self
            .configured
            .is_some_and(|config| config.extent == extent && config.requested == requested)
        {
            return Ok(false);
        }
        let maximum = context.device().limits().max_texture_dimension_2d;
        let caps = self.handle.get_capabilities(context.adapter());
        let config = configuration(
            &caps,
            extent,
            requested,
            maximum,
            cfg!(target_family = "wasm"),
        )
        .ok_or(SurfaceError::Unsupported)?;
        self.handle.configure(context.device(), &config);
        self.configured = Some(ConfiguredSurface {
            extent,
            requested,
            format: config.format.add_srgb_suffix(),
            present_mode: config.present_mode,
        });
        Ok(true)
    }

    /// Acquires a frame that must be presented or dropped before releasing its surface.
    ///
    /// ```compile_fail
    /// use nara_render_core::gpu::{DesktopSurface, SurfaceAcquisition};
    ///
    /// fn release_while_acquired(mut surface: DesktopSurface) {
    ///     if let Ok(SurfaceAcquisition::Ready(frame)) = surface.acquire() {
    ///         surface.release().unwrap();
    ///         drop(frame);
    ///     }
    /// }
    /// ```
    pub fn acquire(&mut self) -> Result<SurfaceAcquisition<'_>, SurfaceError> {
        use wgpu::CurrentSurfaceTexture;

        if !self.lease.can_acquire_frame() {
            return Ok(SurfaceAcquisition::Lost);
        }
        let Some(configured) = self.configured else {
            return Ok(SurfaceAcquisition::Reconfigure);
        };
        let texture = match self.handle.get_current_texture() {
            CurrentSurfaceTexture::Success(texture) => texture,
            CurrentSurfaceTexture::Suboptimal(texture) => {
                self.invalidate();
                texture
            }
            CurrentSurfaceTexture::Timeout => return Ok(SurfaceAcquisition::Retry),
            CurrentSurfaceTexture::Occluded => return Ok(SurfaceAcquisition::Occluded),
            CurrentSurfaceTexture::Outdated => {
                self.invalidate();
                return Ok(SurfaceAcquisition::Reconfigure);
            }
            CurrentSurfaceTexture::Lost => return Ok(SurfaceAcquisition::Lost),
            CurrentSurfaceTexture::Validation => return Err(SurfaceError::Validation),
        };
        Ok(SurfaceAcquisition::Ready(SurfaceFrame {
            texture,
            configured,
            _surface: &self.handle,
        }))
    }

    pub fn invalidate(&mut self) {
        self.configured = None;
    }

    pub fn release(self) -> Result<(), WindowTargetError> {
        drop(self.handle);
        self.lease.confirm_owner_dropped()
    }
}

fn configuration(
    caps: &wgpu::SurfaceCapabilities,
    extent: Extent2d,
    requested: PresentMode,
    maximum: u32,
    browser: bool,
) -> Option<wgpu::SurfaceConfiguration> {
    if extent.is_empty() || extent.width > maximum || extent.height > maximum {
        return None;
    }
    let format = *caps.formats.first()?;
    let first_mode = *caps.present_modes.first()?;
    let requested = match requested {
        PresentMode::AutoVsync => wgpu::PresentMode::AutoVsync,
        PresentMode::AutoNoVsync => wgpu::PresentMode::AutoNoVsync,
        PresentMode::Fifo => wgpu::PresentMode::Fifo,
        PresentMode::Immediate => wgpu::PresentMode::Immediate,
        PresentMode::Mailbox => wgpu::PresentMode::Mailbox,
    };
    let present_mode = if browser {
        wgpu::PresentMode::Fifo
    } else if matches!(
        requested,
        wgpu::PresentMode::AutoVsync | wgpu::PresentMode::AutoNoVsync
    ) || caps.present_modes.contains(&requested)
    {
        requested
    } else if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
        wgpu::PresentMode::Fifo
    } else {
        first_mode
    };
    Some(wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        color_space: wgpu::SurfaceColorSpace::Auto,
        width: extent.width,
        height: extent.height,
        desired_maximum_frame_latency: 2,
        present_mode,
        alpha_mode: wgpu::CompositeAlphaMode::Auto,
        view_formats: if format != format.add_srgb_suffix() {
            vec![format.add_srgb_suffix()]
        } else {
            vec![]
        },
    })
}

#[cfg(test)]
mod tests {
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
        assert!(
            configuration(&Default::default(), extent, PresentMode::Fifo, 320, false).is_none()
        );
    }
}
