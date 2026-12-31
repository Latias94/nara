use super::super::{Projection, pipeline::CutoffMode};
use super::{CanvasView, WgpuRenderError, composite, mask};
use crate::gpu::admission::{inter_stage, raster};
use crate::msaa_plan::STENCIL_FORMAT;
use nara_render_core::gpu::{GpuContext, PipelineTarget};
use wgpu::{TextureFormat, TextureFormatFeatures, TextureUsages as U};

// This pass uses one sample and Stencil8 requires no optional features.
pub(in crate::gpu::sprite_tile) fn stencil_format(
    formats: impl FnOnce(TextureFormat) -> Option<TextureFormatFeatures>,
) -> TextureFormat {
    if formats(STENCIL_FORMAT)
        .is_some_and(|caps| !caps.allowed_usages.contains(U::RENDER_ATTACHMENT))
    {
        TextureFormat::Depth24PlusStencil8
    } else {
        STENCIL_FORMAT
    }
}

impl CanvasView {
    /// Check all requested attachments before registering transient graph slots.
    pub(in crate::gpu::sprite_tile) fn admit(
        &self,
        gpu: &GpuContext,
        format: TextureFormat,
        stencil: Option<TextureFormat>,
    ) -> Result<(), WgpuRenderError> {
        self.admit_with(
            format,
            stencil,
            gpu.format_features(format),
            &gpu.device().limits(),
            CutoffMode::for_backend(gpu.device().adapter_info().backend),
            |target, label, groups, vertices| {
                target.admit_with_vertices(gpu, label, groups, vertices)
            },
        )
    }

    pub(super) fn admit_with(
        &self,
        format: TextureFormat,
        stencil: Option<TextureFormat>,
        caps: TextureFormatFeatures,
        limits: &wgpu::Limits,
        mode: CutoffMode,
        check: impl Fn(
            PipelineTarget<'_>,
            &'static str,
            &[&[wgpu::BindGroupLayoutEntry]],
            &[wgpu::VertexBufferLayout<'_>],
        ) -> Result<(), WgpuRenderError>,
    ) -> Result<(), WgpuRenderError> {
        if self.depth > 0 {
            if !caps.allowed_usages.contains(U::TEXTURE_BINDING) {
                return Err(WgpuRenderError::InvalidTarget(
                    "2D canvas must be sampleable",
                ));
            }
            crate::gpu::admission::check_blendable(caps)?;
            check(
                raster(&[format], None, 1),
                "nara.2d.canvas",
                &[&composite::composite_entries()],
                &[],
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
            check(
                target,
                "nara.2d.clip_mask",
                &[&composite::stencil_entries()],
                &[],
            )?;
            if !self.receivers.is_empty() {
                inter_stage(limits)?;
                for vertex in mask::vertex_layouts() {
                    check(
                        target,
                        "nara.2d.sprite_mask",
                        &[
                            &super::super::textures::sprite_entries(),
                            &mask::threshold_entries(),
                        ],
                        &[vertex, mode.layout(Projection::Clip)],
                    )?;
                }
            }
        }
        Ok(())
    }
}
