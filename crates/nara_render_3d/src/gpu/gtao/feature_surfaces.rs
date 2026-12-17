use super::*;
use crate::gpu::motion::{self, MotionGeometry};
use nara_render_core::gpu::{begin_raster_pass, color_attachment};

impl NormalPipelines {
    pub(in crate::gpu) fn feature_surfaces(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (view, jitter): (&ExtractedView, ViewJitter3d),
        graph: ViewPassResources<'_>,
        motion: Option<&MotionGeometry>,
    ) -> Result<(), WgpuRenderError> {
        let normal = graph.has_write(texture::NORMAL);
        let velocity = graph.has_write(texture::VELOCITY);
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
        let (pipeline, layout) = self.feature[index].get_or_insert_with(|| {
            let shader = context
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some(label),
                    source: wgpu::ShaderSource::Wgsl(
                        crate::shader::builtin::FEATURE_SURFACES().into(),
                    ),
                });
            let targets = [Some(NORMAL_FORMAT.into()), Some(motion::FORMAT.into())];
            let pipeline = RasterPipeline::fullscreen(
                label,
                &shader,
                fragment,
                &targets[usize::from(!normal)..1 + usize::from(velocity)],
            )
            .create(context.device);
            let layout = pipeline.get_bind_group_layout(0);
            (pipeline, layout)
        });
        let depth = graph.read(texture::DEPTH)?;
        let prior = graph.read(texture::DEPTH_SNAPSHOT)?;
        let mut ids = [depth.allocation_id, prior.allocation_id, None, None];
        let mut entries = vec![
            texture_binding(1, depth.target.view),
            texture_binding(8, prior.target.view),
        ];
        let mut targets = Vec::new();
        let uniform;
        if normal {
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
            targets.push(color_attachment(
                graph.write(texture::NORMAL)?.target.view,
                wgpu::LoadOp::Load,
                None,
            ));
        }
        if velocity {
            let geometry = motion.ok_or(WgpuRenderError::InvalidTarget(
                "missing feature motion view",
            ))?;
            ids[3] = Some(geometry.residency());
            entries.push(geometry.view());
            targets.push(color_attachment(
                graph.write(texture::VELOCITY)?.target.view,
                wgpu::LoadOp::Load,
                None,
            ));
        }
        let group = self.groups.group(context, layout, (label, &entries), ids);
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
