//! Read output pixels and write straight-alpha PNG captures.

use super::*;

impl OffscreenRunner {
    /// Reads the primary output as tightly packed, premultiplied sRGB RGBA8.
    pub fn readback_primary(
        &self,
        output: &RenderFrameOutput,
    ) -> Result<Vec<u8>, OffscreenRunnerError> {
        self.readback_target(
            output,
            self.primary.ok_or(OffscreenRunnerError::NoPrimaryImage)?,
        )
    }

    /// Reads an image output as tightly packed, premultiplied sRGB RGBA8.
    pub fn readback_target(
        &self,
        output: &RenderFrameOutput,
        image: Handle<RenderImage2d>,
    ) -> Result<Vec<u8>, OffscreenRunnerError> {
        self.read_image(&Self::image(output, image)?.1)
    }

    /// Writes the primary output as a straight-alpha sRGB PNG.
    pub fn write_primary_png(
        &self,
        output: &RenderFrameOutput,
        path: impl AsRef<Path>,
    ) -> Result<(), OffscreenRunnerError> {
        let (packet, image) = Self::image(
            output,
            self.primary.ok_or(OffscreenRunnerError::NoPrimaryImage)?,
        )?;
        let extent = packet.extent();
        let mut pixels = self.read_image(image)?;
        unpremultiply_srgb_rgba8(&mut pixels);
        Ok(write_rgba8_png(path, extent.width, extent.height, &pixels)?)
    }

    pub(super) fn image(
        output: &RenderFrameOutput,
        image: Handle<RenderImage2d>,
    ) -> Result<&(RenderImagePacket, WgpuImageOutput), OffscreenRunnerError> {
        output
            .images
            .iter()
            .find(|(packet, _)| packet.image() == image)
            .ok_or(OffscreenRunnerError::MissingImage(image))
    }

    /// Returns whether the runner's reusable readback staging buffer is currently populated.
    pub fn has_cached_readback(&self) -> bool {
        self.readback.borrow().has_staging_buffer()
    }

    fn read_image(&self, image: &WgpuImageOutput) -> Result<Vec<u8>, OffscreenRunnerError> {
        self.wait_for_worker()?;
        if let Some(reply) = self.returned.get() {
            reply.output.as_ref().map_err(Clone::clone)?;
        }
        Ok(self.readback.borrow_mut().read_image_rgba8(
            self.renderer().context(),
            image,
            self.config.readback_timeout,
        )?)
    }
}
