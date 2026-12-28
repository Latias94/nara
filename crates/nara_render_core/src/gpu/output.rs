use crate::gpu::GpuAllocationId;
use std::sync::{Arc, OnceLock};

use crate::{Extent2d, RenderPresentationStamp};

use super::{
    GpuContext, GpuSubmission, GpuWorkStatus, RenderTargetView, WgpuRenderError,
    texture_cache::TextureLease,
};

/// A pooled sRGB or linear HDR offscreen image with premultiplied alpha.
///
/// The producer retains its lease through verified completion. Pass the output to
/// [`super::GpuContext::submit`] or bind it via [`super::ComputeBinding::ImageOutput`]
/// when submitting a consumer on the same device.
#[derive(Clone, Debug)]
pub struct WgpuImageOutput(pub(super) Arc<TextureLease>, Arc<OnceLock<ProductionStamp>>);

#[derive(Debug)]
struct ProductionStamp {
    ticket: GpuSubmission,
    stamp: RenderPresentationStamp,
}

impl PartialEq for WgpuImageOutput {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.1, &other.1)
    }
}

impl WgpuImageOutput {
    pub const fn format_for(packet: crate::RenderImagePacket) -> wgpu::TextureFormat {
        if packet.is_hdr() {
            Self::HDR_FORMAT
        } else {
            Self::FORMAT
        }
    }

    pub const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
    pub const HDR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

    /// Retains an image lease issued for a single-mip, single-sample output target.
    pub fn new(lease: Arc<TextureLease>) -> Result<Self, WgpuRenderError> {
        let descriptor = lease.descriptor();
        if !matches!(descriptor.format, Self::FORMAT | Self::HDR_FORMAT)
            || descriptor.dimension != wgpu::TextureDimension::D2
            || descriptor.view_dimension != Some(wgpu::TextureViewDimension::D2)
            || descriptor.view_aspect != wgpu::TextureAspect::All
            || descriptor.sample_count != 1
            || descriptor.mip_level_count != 1
            || descriptor.size.depth_or_array_layers != 1
            || !descriptor.usage.contains(
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            )
        {
            return Err(WgpuRenderError::InvalidTarget(
                "an image output requires a single-mip, single-sample sRGB or HDR 2D attachment",
            ));
        }
        Ok(Self(lease, Arc::default()))
    }

    pub(super) fn matches_target(
        &self,
        gpu: &GpuContext,
        packet: crate::RenderImagePacket,
    ) -> bool {
        self.0.is_live_on(gpu)
            && self.extent() == packet.extent()
            && self.0.descriptor().format == Self::format_for(packet)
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
            .set(ProductionStamp {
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
    pub fn allocation_id(&self) -> GpuAllocationId {
        self.0.allocation_id()
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/output.rs"]
mod tests;
