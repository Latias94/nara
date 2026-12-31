use super::{CanvasView, WgpuRenderError, composite, mask};
use crate::gpu::admission::raster;
use crate::msaa_plan::STENCIL_FORMAT;
use nara_render_core::gpu::GpuContext;

// Keep stencil semantics on devices exposing only a combined attachment.
pub(in crate::gpu::sprite_tile) fn stencil_format(gpu: Option<&GpuContext>) -> wgpu::TextureFormat {
    if gpu.is_some_and(|gpu| {
        raster(&[], Some(STENCIL_FORMAT), 1)
            .admit(gpu, "nara.2d.stencil", &[])
            .is_err()
    }) {
        wgpu::TextureFormat::Depth24PlusStencil8
    } else {
        STENCIL_FORMAT
    }
}

impl CanvasView {
    /// Check all requested attachments before registering transient graph slots.
    pub(in crate::gpu::sprite_tile) fn admit(
        &self,
        gpu: &nara_render_core::gpu::GpuContext,
        format: wgpu::TextureFormat,
        stencil: Option<wgpu::TextureFormat>,
    ) -> Result<(), WgpuRenderError> {
        use crate::gpu::admission::{blendable, formats};
        use wgpu::TextureUsages as U;
        let caps = formats(gpu, format);
        if self.depth > 0 {
            if !caps.allowed_usages.contains(U::TEXTURE_BINDING) {
                return Err(WgpuRenderError::InvalidTarget(
                    "2D canvas must be sampleable",
                ));
            }
            blendable(gpu, format)?;
            raster(&[format], None, 1).admit(
                gpu,
                "nara.2d.canvas",
                &[&composite::composite_entries()],
            )?;
        }
        if !self.copies.is_empty()
            && (!caps
                .allowed_usages
                .contains(U::COPY_SRC | U::COPY_DST | U::TEXTURE_BINDING)
                || !caps
                    .flags
                    .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE))
        {
            return Err(WgpuRenderError::InvalidTarget(
                "2D back buffer requires a filterable copy format",
            ));
        }
        if stencil.is_some() {
            let target = raster(&[], stencil, 1);
            target.admit(gpu, "nara.2d.clip_mask", &[&composite::stencil_entries()])?;
            if !self.receivers.is_empty() {
                let mode = super::super::pipeline::CutoffMode::for_backend(
                    gpu.device().adapter_info().backend,
                );
                for vertex in mask::vertex_layouts() {
                    target.admit_with_vertices(
                        gpu,
                        "nara.2d.sprite_mask",
                        &[
                            &super::super::textures::sprite_entries(),
                            &mask::threshold_entries(),
                        ],
                        &[vertex, mode.layout(super::super::Projection::Clip)],
                    )?;
                }
            }
        }
        Ok(())
    }
}
