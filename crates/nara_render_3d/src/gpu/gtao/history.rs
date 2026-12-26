use super::*;

pub(in crate::gpu) struct OpaqueHistoryInputs<'a> {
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

#[derive(Clone, Hash, PartialEq, Eq)]
struct CaptureGroupKey {
    depth: wgpu::TextureView,
    indirect: wgpu::TextureView,
    opaque_color: wgpu::TextureView,
    normalization: wgpu::Buffer,
}

pub(super) struct OpaqueHistory {
    capture: wgpu::RenderPipeline,
    capture_layout: wgpu::BindGroupLayout,
    groups: ResidencyBindGroupCache<CaptureGroupKey>,
}

impl OpaqueHistory {
    pub(super) fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        shader: &wgpu::ShaderModule,
    ) -> Self {
        let capture = create_pipeline(
            device,
            cache,
            shader,
            LABEL,
            "fs_opaque_history",
            &[
                Some(FORMAT.into()),
                Some(wgpu::TextureFormat::R32Float.into()),
                Some(FORMAT.into()),
            ],
        );
        let capture_layout = capture.get_bind_group_layout(0);
        Self {
            capture,
            capture_layout,
            groups: ResidencyBindGroupCache::default(),
        }
    }

    pub(super) fn begin_frame(&mut self) {
        self.groups.begin_frame();
    }

    pub(super) fn previous(
        &self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        temporal: ViewTemporalContext,
        neutral: &wgpu::TextureView,
    ) -> Result<Option<PreviousLighting>, WgpuRenderError> {
        // The core rebases prev_origin and only supplies history from consecutive submissions.
        let reset = temporal.reset_lighting;
        let requests =
            history_descriptors(context.target.extent).map(|(slot, desc)| (slot, desc, reset));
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
    ) -> Result<(), WgpuRenderError> {
        let requests =
            history_descriptors(context.target.extent).map(|(slot, desc)| (slot, desc, false));
        let outputs = match context.prepare_history_group(view.id, requests) {
            Ok(pairs) => pairs.map(|pair| pair.current.clone()),
            Err(WgpuRenderError::Capacity(_) | WgpuRenderError::TargetsBusy) => return Ok(()),
            Err(error) => return Err(error),
        };
        let normalization = [exposure.recip(), 0.0, 0.0, 0.0];
        let (normalization, norm_alloc) = context.upload_buffer_with_allocation(
            LABEL,
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&normalization),
        )?;
        let depth_res = inputs.depth;
        let opaque_res = inputs.opaque_color;
        let (indirect, indirect_alloc) = if let Some(res) = inputs.indirect {
            (res.target.view, res.allocation_id)
        } else {
            (neutral, None)
        };
        let key = CaptureGroupKey {
            depth: depth_res.target.view.clone(),
            indirect: indirect.clone(),
            opaque_color: opaque_res.target.view.clone(),
            normalization: normalization.clone(),
        };
        let group = self.groups.optional(
            key,
            [
                Some(norm_alloc),
                depth_res.allocation_id,
                indirect_alloc,
                opaque_res.allocation_id,
            ],
            || {
                bind_group(
                    context.device,
                    LABEL,
                    &self.capture_layout,
                    &[
                        texture_binding(1, depth_res.target.view),
                        texture_binding(2, indirect),
                        texture_binding(6, opaque_res.target.view),
                        buffer_binding(7, &normalization, 0, wgpu::BufferSize::new(16)),
                    ],
                )
            },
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
        Ok(())
    }
}
