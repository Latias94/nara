use std::sync::{Arc, OnceLock, Weak};

use crate::{Extent2d, RenderPresentationStamp};

use super::{
    GpuContext, GpuSubmission, GpuWorkStatus, RenderTargetView, WgpuRenderError,
    texture_cache::TextureLease,
};

/// A pooled offscreen image in sRGB with premultiplied alpha.
///
/// The producer retains its lease through verified completion. Pass the output to
/// [`super::GpuContext::submit`] when submitting a consumer on the same device.
#[derive(Clone, Debug)]
pub struct WgpuImageOutput(pub(super) Arc<TextureLease>, Arc<OnceLock<ImageProduction>>);

#[derive(Debug)]
struct ImageProduction {
    ticket: GpuSubmission,
    stamp: RenderPresentationStamp,
}

impl WgpuImageOutput {
    pub const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

    /// Retains an sRGB image lease issued for a single-mip, single-sample output target.
    pub fn new(lease: Arc<TextureLease>) -> Result<Self, WgpuRenderError> {
        let descriptor = lease.descriptor();
        if descriptor.format != Self::FORMAT
            || descriptor.dimension != wgpu::TextureDimension::D2
            || descriptor.view_dimension != Some(wgpu::TextureViewDimension::D2)
            || descriptor.sample_count != 1
            || descriptor.mip_level_count != 1
            || descriptor.size.depth_or_array_layers != 1
            || !descriptor.usage.contains(
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            )
        {
            return Err(WgpuRenderError::InvalidTarget(
                "an image output requires a single-mip, single-sample sRGB 2D attachment",
            ));
        }
        Ok(Self(lease, Arc::default()))
    }

    pub fn producer(&self) -> Option<&GpuSubmission> {
        Some(&self.1.get()?.ticket)
    }

    pub(super) fn texture_for_submission(
        &self,
        gpu: &GpuContext,
    ) -> Result<&wgpu::Texture, WgpuRenderError> {
        let producer = self.producer().ok_or(WgpuRenderError::StaleSubmission)?;
        if producer.ticket().epoch != gpu.epoch()
            || matches!(
                producer.status(),
                GpuWorkStatus::Failed | GpuWorkStatus::Cancelled
            )
        {
            return Err(WgpuRenderError::StaleSubmission);
        }
        self.native_texture()
            .ok_or(WgpuRenderError::StaleSubmission)
    }

    /// Identifies the exact rendering held by a live lease for presented input queries.
    pub fn presentation_stamp(&self) -> Option<RenderPresentationStamp> {
        self.native_texture()?;
        Some(self.1.get()?.stamp)
    }

    pub(super) fn mark_produced(&self, ticket: &GpuSubmission, stamp: RenderPresentationStamp) {
        self.1
            .set(ImageProduction {
                ticket: ticket.clone(),
                stamp,
            })
            .expect("image submitted twice");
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

    /// Tracks the physical view across pool checkouts without retaining a texture lease.
    /// The token expires when the texture is discarded or evicted from the pool.
    #[must_use]
    pub fn weak_residency(&self) -> Weak<()> {
        self.0.weak_residency()
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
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
}
