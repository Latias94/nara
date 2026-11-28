use std::sync::Arc;

use crate::Extent2d;

use super::{RenderTargetView, WgpuRenderError, texture_cache::TextureLease};

/// A pooled offscreen image in sRGB with premultiplied alpha.
///
/// Sample its texture on the renderer's queue. When passing it to another renderer, retain a
/// clone as long as that renderer can sample it, including until its last submitted use completes.
/// The producer already holds its own reference until the render submission completes.
#[derive(Clone, Debug)]
pub struct WgpuImageOutput(pub(super) Arc<TextureLease>);

impl WgpuImageOutput {
    pub const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

    /// Retains an sRGB image lease issued for a single-sample output target.
    pub fn new(lease: Arc<TextureLease>) -> Result<Self, WgpuRenderError> {
        let descriptor = lease.descriptor();
        if descriptor.format != Self::FORMAT
            || descriptor.dimension != wgpu::TextureDimension::D2
            || descriptor.view_dimension != Some(wgpu::TextureViewDimension::D2)
            || descriptor.sample_count != 1
            || descriptor.size.depth_or_array_layers != 1
            || !descriptor.usage.contains(
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            )
        {
            return Err(WgpuRenderError::InvalidTarget(
                "an image output requires an sRGB 2D attachment",
            ));
        }
        Ok(Self(lease))
    }

    pub fn extent(&self) -> Extent2d {
        self.0.target().extent
    }

    /// Borrows the attachment while its device is usable.
    pub fn target(&self) -> Option<RenderTargetView<'_>> {
        self.native_texture().map(|_| self.0.target())
    }

    /// Returns the texture while its device is usable.
    pub fn native_texture(&self) -> Option<&wgpu::Texture> {
        self.0.texture()
    }

    pub fn native_view(&self) -> Option<&wgpu::TextureView> {
        self.target().map(|target| target.view)
    }
}
