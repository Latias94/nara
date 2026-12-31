//! A worker submission owns its image and surface until the host presents or discards it.
use super::*;
use crate::surface::AcquiredImage;
use nara_render_core::gpu::SurfaceFrameTarget;

#[derive(Debug)]
pub(super) enum Unavailable {
    Skipped,
    Detached,
    Error(SurfaceError),
}
pub(super) struct Presented {
    pub surface: DesktopSurface,
    pub result: Result<Option<WindowPresentationStamp>, WgpuRenderError>,
}
impl From<SurfaceError> for Unavailable {
    fn from(error: SurfaceError) -> Self {
        Self::Error(error)
    }
}

enum Image {
    Acquired(AcquiredImage),
    #[cfg(test)]
    Probe(Arc<()>),
}

pub(super) struct Drawable {
    // Implicit cancellation must release the view and texture before the surface.
    view: wgpu::TextureView,
    image: Image,
    surface: DesktopSurface,
    gpu: GpuContext,
    index: u64,
    format: wgpu::TextureFormat,
    pub mode: wgpu::PresentMode,
    pub permit: nara_window::PresentationPermit,
}
impl SurfaceFrameTarget for Drawable {
    type View<'a> = wgpu::TextureView;
    fn format(&self) -> wgpu::TextureFormat {
        self.format
    }
    fn create_view(&self) -> wgpu::TextureView {
        self.view.clone()
    }
    fn texture_view<'a, 'b>(view: &'a Self::View<'b>) -> &'a wgpu::TextureView
    where
        Self: 'b,
    {
        view
    }
}
impl Drawable {
    pub fn acquire(
        mut surface: DesktopSurface,
        gpu: GpuContext,
        stamp: WindowSurfaceStamp,
        index: u64,
        extent: Extent2d,
        #[cfg(feature = "gpu-resource-stats")] acquire_wait_ns: &mut u64,
    ) -> Result<Self, Box<(DesktopSurface, Unavailable)>> {
        let mut acquire = || {
            let owner = gpu.owner().map_err(SurfaceError::Gpu)?;
            match surface.acquire_owned(
                &gpu,
                &owner,
                stamp,
                #[cfg(feature = "gpu-resource-stats")]
                acquire_wait_ns,
            )? {
                SurfaceAcquisition::Ready(frame) if frame.extent() == extent => {
                    let view = frame.create_view().view().clone();
                    Ok((
                        view,
                        frame.format(),
                        frame.present_mode(),
                        frame.permit(),
                        frame.into_image(),
                    ))
                }
                SurfaceAcquisition::Skipped => Err(Unavailable::Skipped),
                _ => Err(Unavailable::Detached),
            }
        };
        match acquire() {
            Ok((view, format, mode, permit, image)) => Ok(Self {
                view,
                format,
                mode,
                permit,
                image: Image::Acquired(image),
                surface,
                gpu,
                index,
            }),
            Err(reason) => Err(Box::new((surface, reason))),
        }
    }

    #[cfg(test)]
    pub(super) fn probe(
        surface: DesktopSurface,
        gpu: &GpuContext,
        view: wgpu::TextureView,
        held: Arc<()>,
    ) -> Self {
        Self {
            view,
            format: wgpu::TextureFormat::Rgba8Unorm,
            mode: wgpu::PresentMode::Fifo,
            permit: surface.probe_permit(gpu),
            image: Image::Probe(held),
            surface,
            gpu: gpu.clone(),
            index: 0,
        }
    }

    pub fn discard(self) -> DesktopSurface {
        self.surface
    }

    pub fn finish(
        mut self,
        present: bool,
        #[cfg(feature = "gpu-resource-stats")] present_wait_ns: &mut u64,
    ) -> Presented {
        drop(self.view);
        let result = match self.image {
            Image::Acquired(image) if present => self.surface.resume_frame(image).present_timed(
                &self.gpu,
                self.index,
                #[cfg(feature = "gpu-resource-stats")]
                present_wait_ns,
            ),
            Image::Acquired(image) => {
                drop(image);
                Ok(None)
            }
            #[cfg(test)]
            Image::Probe(held) => {
                assert!(!present);
                drop(held);
                Ok(None)
            }
        };
        Presented {
            surface: self.surface,
            result,
        }
    }
}
