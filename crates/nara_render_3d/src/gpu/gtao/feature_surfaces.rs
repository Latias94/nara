use super::*;
use nara_render_core::gpu::{begin_raster_pass, color_attachment};

pub(in crate::gpu) struct FeatureSurfaceInputs<'a> {
    pub(in crate::gpu) depth: GraphTexture<'a>,
    pub(in crate::gpu) prior_depth: GraphTexture<'a>,
    pub(in crate::gpu) normal: Option<RenderTargetView<'a>>,
    pub(in crate::gpu) velocity: Option<RenderTargetView<'a>>,
    pub(in crate::gpu) motion: Option<(wgpu::BindGroupEntry<'a>, GpuAllocationId)>,
}

#[cfg(test)]
#[test]
fn webgpu_core_feature_surface_shader_layout() {
    nara_pbr_shader::binding_budget::assert_webgpu_core(
        "feature_surfaces",
        crate::shader::builtin::FEATURE_SURFACES(),
        false,
    );
}

impl NormalPipelines {
    pub(in crate::gpu) fn prewarm_feature(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        normal: bool,
        velocity: bool,
    ) -> Result<(usize, bool), WgpuRenderError> {
        let (index, fragment) = match (normal, velocity) {
            (true, true) => (0, "fs_both"),
            (true, false) => (1, "fs_normal"),
            (false, true) => (2, "fs_velocity"),
            _ => {
                return Err(WgpuRenderError::InvalidTarget(
                    "missing feature surface targets",
                ));
            }
        };
        let label = "nara_3d_feature_depth_surfaces";
        let hit = self.feature[index].is_some();
        self.feature[index].get_or_insert_with(|| {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::FEATURE_SURFACES().into()),
            });
            let targets = [
                Some(NORMAL_FORMAT.into()),
                Some(wgpu::TextureFormat::Rg16Float.into()),
            ];
            let pipeline = RasterPipeline::fullscreen(
                label,
                &shader,
                fragment,
                &targets[usize::from(!normal)..1 + usize::from(velocity)],
            )
            .with_cache(cache)
            .create(device);
            let layout = pipeline.get_bind_group_layout(0);
            (pipeline, layout)
        });
        Ok((index, hit))
    }

    pub(in crate::gpu) fn feature_surfaces(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, jitter): (&ExtractedView, ViewJitter3d),
        inputs: FeatureSurfaceInputs<'_>,
    ) -> Result<(), WgpuRenderError> {
        let normal = inputs.normal.is_some();
        let velocity = inputs.velocity.is_some();
        let label = "nara_3d_feature_depth_surfaces";
        let (index, _) =
            self.prewarm_feature(context.device, context.pipeline_cache(), normal, velocity)?;
        let (pipeline, layout) = self.feature[index].as_ref().unwrap();
        let depth = inputs.depth;
        let prior = inputs.prior_depth;
        let mut ids = [depth.allocation_id, prior.allocation_id, None, None];
        let mut entries = vec![
            texture_binding(1, depth.target.view),
            texture_binding(8, prior.target.view),
        ];
        let mut targets = Vec::new();
        let uniform;
        if let Some(normal) = inputs.normal {
            let settings = GtaoView::for_reconstruction(view, 0.0, 0.0, jitter).ok_or(
                WgpuRenderError::InvalidTarget("invalid feature normal camera"),
            )?;
            let (buffer, id) = context.upload_buffer_with_allocation(
                NORMAL,
                wgpu::BufferUsages::UNIFORM,
                bytemuck::bytes_of(&settings),
            )?;
            uniform = buffer;
            ids[2] = Some(id);
            entries.push(buffer_binding(0, &uniform, 0, VIEW_SIZE));
            targets.push(color_attachment(normal.view, wgpu::LoadOp::Load, None));
        }
        if let Some(velocity) = inputs.velocity {
            let (view_binding, residency) = inputs.motion.ok_or(WgpuRenderError::InvalidTarget(
                "missing feature motion view",
            ))?;
            ids[3] = Some(residency);
            entries.push(view_binding);
            targets.push(color_attachment(velocity.view, wgpu::LoadOp::Load, None));
        }
        let group = self.groups.group(
            context.device,
            layout,
            (BindGroupKind::PostProcess, label, &entries),
            ids,
        );
        let mut raster = begin_raster_pass(context.encoder, label, &targets, None);
        set_viewport(&mut raster, view.viewport);
        raster.set_pipeline(pipeline);
        raster.set_bind_group(0, &group, &[]);
        raster.draw(0..3, 0..1);
        drop(raster);
        context.record_draw_calls(1);
        Ok(())
    }
}
