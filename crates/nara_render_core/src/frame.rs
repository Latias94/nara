pub use nara_render_frame::frame::*;

#[cfg(feature = "wgpu")]
pub(crate) type RecordedImages = std::collections::HashMap<
    nara_asset::Handle<crate::RenderImage2d>,
    crate::gpu::WgpuImageOutput,
>;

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
        recorded.get(&image)
    }
}

#[cfg(feature = "wgpu")]
pub(crate) fn bind_recorded_images(packet: &mut RenderFramePacket, images: &RecordedImages) {
    let filtered: RecordedImages = packet
        .image_inputs()
        .iter()
        .filter_map(|id| images.get(id).map(|output| (*id, output.clone())))
        .collect();
    packet.set_recorded_images(std::sync::Arc::new(filtered));
}
