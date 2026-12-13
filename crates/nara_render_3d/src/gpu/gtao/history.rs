use std::collections::HashMap;

use nara_render_core::RenderTarget;

use super::*;

const INDIRECT: &str = "nara.3d.ssil";
const LABEL: &str = "nara_3d_opaque_radiance_history";

pub(in crate::gpu) fn history_descriptors(
    extent: Extent2d,
) -> [(&'static str, PooledTextureDescriptor); 3] {
    let [radiance, depth] = Render3dShared::opaque_history_descriptors(extent);
    [radiance, depth, (INDIRECT, descriptor(extent))]
}

pub(super) struct PreviousLighting {
    pub(super) views: [wgpu::TextureView; 3],
    pub(super) valid: bool,
}

pub(super) struct OpaqueHistory {
    capture: wgpu::RenderPipeline,
    origins: HashMap<(RenderTarget, RenderViewId), (u64, [f64; 3])>,
}

impl OpaqueHistory {
    pub(super) fn new(device: &wgpu::Device, shader: &wgpu::ShaderModule) -> Self {
        Self {
            capture: RasterPipeline::fullscreen(
                LABEL,
                shader,
                "fs_opaque_history",
                &[
                    Some(FORMAT.into()),
                    Some(wgpu::TextureFormat::R32Float.into()),
                    Some(FORMAT.into()),
                ],
            )
            .create(device),
            origins: HashMap::new(),
        }
    }

    pub(super) fn previous(
        &self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
        neutral: &wgpu::TextureView,
    ) -> Result<PreviousLighting, WgpuRenderError> {
        let same_origin =
            self.origins
                .get(&(temporal.target, view.id))
                .is_some_and(|&(sequence, origin)| {
                    sequence.saturating_add(1) == temporal.submission_sequence
                        && origin == temporal.world_origin_offset
                });
        let reset = temporal.reset_geometry || temporal.reset_lighting || !same_origin;
        let requests =
            history_descriptors(context.target.extent).map(|(slot, desc)| (slot, desc, reset));
        match context.prepare_history_group(view.id, requests) {
            Ok(pairs) => Ok(PreviousLighting {
                valid: !reset && pairs.iter().all(|pair| pair.history_valid),
                views: pairs.map(|pair| pair.prev.unwrap_or(neutral).clone()),
            }),
            Err(WgpuRenderError::Capacity(_) | WgpuRenderError::TargetsBusy) => {
                Ok(PreviousLighting {
                    valid: false,
                    views: std::array::from_fn(|_| neutral.clone()),
                })
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        pass: ViewPassResources<'_>,
        (exposure, temporal): (f32, ViewTemporalContext),
        neutral: &wgpu::TextureView,
    ) -> Result<(), WgpuRenderError> {
        let requests =
            history_descriptors(context.target.extent).map(|(slot, desc)| (slot, desc, false));
        let outputs = match context.prepare_history_group(view.id, requests) {
            Ok(pairs) => pairs.map(|pair| pair.current.clone()),
            Err(WgpuRenderError::Capacity(_) | WgpuRenderError::TargetsBusy) => return Ok(()),
            Err(error) => return Err(error),
        };
        let normalization = [exposure.recip(), 0.0, 0.0, 0.0];
        let normalization = context.upload_buffer(
            LABEL,
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&normalization),
        )?;
        let indirect = if pass.has_read(texture::GTAO) {
            pass.read(texture::GTAO)?.target.view
        } else {
            neutral
        };
        let group = bind_group(
            context.device,
            LABEL,
            &self.capture.get_bind_group_layout(0),
            &[
                texture_binding(1, pass.read(texture::DEPTH)?.target.view),
                texture_binding(2, indirect),
                texture_binding(6, pass.read(texture::OPAQUE_COLOR)?.target.view),
                buffer_binding(7, &normalization, 0, wgpu::BufferSize::new(16)),
            ],
        );
        let targets = [
            wgpu::Color::BLACK,
            wgpu::Color::TRANSPARENT,
            NEUTRAL_INDIRECT,
        ];
        let attachments = std::array::from_fn::<_, 3, _>(|i| {
            Some(wgpu::RenderPassColorAttachment {
                view: &outputs[i],
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(targets[i]),
                    store: wgpu::StoreOp::Store,
                },
            })
        });
        {
            let mut raster = context
                .encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some(LABEL),
                    color_attachments: &attachments,
                    ..Default::default()
                });
            set_viewport(&mut raster, view.viewport);
            raster.set_pipeline(&self.capture);
            raster.set_bind_group(0, &group, &[]);
            raster.draw(0..3, 0..1);
        }
        context.record_draw_calls(1);
        for (slot, _, _) in requests {
            context.mark_history_written(view.id, slot);
        }
        self.origins
            .retain(|_, (sequence, _)| sequence.saturating_add(8) >= temporal.submission_sequence);
        self.origins.insert(
            (temporal.target, view.id),
            (temporal.submission_sequence, temporal.world_origin_offset),
        );
        Ok(())
    }
}
