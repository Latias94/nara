pub use nara_render_frame::frame::*;

#[cfg(feature = "wgpu")]
type RecordedImages = Vec<(crate::RenderImagePacket, crate::gpu::WgpuImageOutput)>;

/// GPU-side recorded frame-image accessors on [`RenderFramePacket`].
#[cfg(feature = "wgpu")]
pub trait RenderFramePacketExt {
    /// Borrows a declared producer output while recording the consuming target.
    fn frame_image_output(
        &self,
        image: nara_asset::Handle<crate::RenderImage2d>,
    ) -> Option<&crate::gpu::WgpuImageOutput>;
}

#[cfg(feature = "wgpu")]
impl RenderFramePacketExt for RenderFramePacket {
    fn frame_image_output(
        &self,
        image: nara_asset::Handle<crate::RenderImage2d>,
    ) -> Option<&crate::gpu::WgpuImageOutput> {
        let recorded = self.recorded_images()?.downcast_ref::<RecordedImages>()?;
        recorded
            .iter()
            .find(|(packet, _)| packet.image() == image)
            .map(|(_, output)| output)
    }
}

#[cfg(feature = "wgpu")]
pub(crate) fn bind_recorded_images(
    packet: &mut RenderFramePacket,
    images: &[(crate::RenderImagePacket, crate::gpu::WgpuImageOutput)],
) {
    let filtered: RecordedImages = images
        .iter()
        .filter(|(entry, _)| packet.image_inputs().contains(&entry.image()))
        .cloned()
        .collect();
    packet.set_recorded_images(std::sync::Arc::new(filtered));
}
