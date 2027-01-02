use super::*;
use crate::gpu::GpuResult;

pub(in crate::gpu) struct OpaqueHistoryInputs<'a> {
    pub(in crate::gpu) jitter: ViewJitter3d,
    pub(in crate::gpu) depth: GraphTexture<'a>,
    pub(in crate::gpu) opaque_color: GraphTexture<'a>,
    pub(in crate::gpu) indirect: Option<GraphTexture<'a>>,
}

const INDIRECT: &str = "nara.3d.ssil";
const LABEL: &str = "nara_3d_opaque_radiance_history";

pub(in crate::gpu) fn history_descriptors(
    extent: Extent2d,
) -> [(&'static str, PooledTextureDescriptor); 3] {
    let [radiance, depth] = crate::gpu::screen_lighting::opaque_history_descriptors(extent);
    [radiance, depth, (INDIRECT, descriptor(extent))]
}

pub(super) struct PreviousLighting {
    pub(super) views: [wgpu::TextureView; 3],
    pub(super) residencies: [Option<nara_render_core::gpu::GpuAllocationId>; 3],
    pub(super) valid: bool,
}

pub(super) struct OpaqueHistory {
    capture: wgpu::RenderPipeline,
    capture_layout: wgpu::BindGroupLayout,
    groups: PassBindings,
}

impl OpaqueHistory {
    pub(super) fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        shader: &wgpu::ShaderModule,
    ) -> Self {
        let (capture, capture_layout) = Auxiliary::Gtao(2).build(device, cache, shader);
        Self {
            capture,
            capture_layout,
            groups: PassBindings::default(),
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.groups.begin_frame();
    }

    pub(super) fn previous(
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
        neutral: &wgpu::TextureView,
    ) -> GpuResult<Option<PreviousLighting>> {
        // The core rebases prev_origin and only supplies history from consecutive submissions.
        let reset = temporal.reset_lighting;
        let requests = history_descriptors(
            context
                .view_plan(view.id)
                .ok_or(WgpuRenderError::InvalidTarget("missing SSIL view plan"))?
                .resolution
                .render_allocation,
        )
        .map(|(slot, desc)| (slot, desc, reset));
        match context.prepare_history_group(view.id, requests) {
            Ok(pairs) => {
                let valid = !reset && pairs.iter().all(|pair| pair.history_valid);
                let residencies = pairs.each_ref().map(|pair| pair.prev_residency);
                let views = pairs.map(|pair| pair.prev.unwrap_or(neutral).clone());
                Ok(Some(PreviousLighting {
                    valid,
                    views,
                    residencies,
                }))
            }
            Err(WgpuRenderError::Capacity(_) | WgpuRenderError::TargetsBusy) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        inputs: OpaqueHistoryInputs<'_>,
        exposure: f32,
        neutral: &wgpu::TextureView,
    ) -> GpuResult {
        let requests = history_descriptors(
            context
                .view_plan(view.id)
                .ok_or(WgpuRenderError::InvalidTarget("missing SSIL view plan"))?
                .resolution
                .render_allocation,
        )
        .map(|(slot, desc)| (slot, desc, false));
        let outputs = match context.prepare_history_group(view.id, requests) {
            Ok(pairs) => pairs.map(|pair| pair.current.clone()),
            Err(WgpuRenderError::Capacity(_) | WgpuRenderError::TargetsBusy) => return Ok(()),
            Err(error) => return Err(error),
        };
        let normalization = [
            exposure.recip(),
            f32::from(inputs.indirect.is_some()),
            0.0,
            0.0,
        ];
        let (normalization, norm_alloc) =
            crate::gpu::bindings::uniform(context, LABEL, &normalization)?;
        let (camera, camera_alloc) = normal_uniform(context, view, inputs.jitter)?;
        let depth_res = inputs.depth;
        let opaque_res = inputs.opaque_color;
        let (indirect, indirect_alloc) = if let Some(res) = inputs.indirect {
            (res.target.view, res.allocation_id)
        } else {
            (neutral, None)
        };
        let group = self.groups.group(
            context.device,
            &self.capture_layout,
            (
                BindGroupKind::Other,
                LABEL,
                &[
                    buffer_binding(0, &camera, 0, VIEW_SIZE),
                    texture_binding(1, depth_res.target.view),
                    texture_binding(2, indirect),
                    texture_binding(6, opaque_res.target.view),
                    buffer_binding(7, &normalization, 0, wgpu::BufferSize::new(16)),
                ],
            ),
            [
                Some(camera_alloc),
                Some(norm_alloc),
                depth_res.allocation_id,
                indirect_alloc,
                opaque_res.allocation_id,
            ],
        );
        let targets = [
            wgpu::Color::BLACK,
            wgpu::Color::TRANSPARENT,
            NEUTRAL_INDIRECT,
        ];
        let attachments = std::array::from_fn::<_, 3, _>(|i| {
            color_attachment(&outputs[i], wgpu::LoadOp::Clear(targets[i]), None)
        });
        fullscreen(
            context,
            LABEL,
            view.viewport,
            &self.capture,
            &group,
            &attachments,
        );
        for (slot, _, _) in requests {
            context.mark_history_written(view.id, slot);
        }
        Ok(())
    }
}
