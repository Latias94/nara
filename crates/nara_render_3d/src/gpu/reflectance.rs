use nara_render_core::gpu::{
    GraphPass, RenderPassContext, WgpuRenderError, begin_raster_pass, bind_group, color_attachment,
    depth_attachment, texture_binding,
};

use super::{DeviceData, DrawPass, ViewRecord, pipeline::RasterPipeline, set_viewport};

pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const LABEL: &str = "nara_3d_reflectance";

impl DeviceData {
    pub(super) fn record_reflectance(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let batches = record.batches.all_opaque();
        let scene_color = (!record.batches.scene_color_opaque().is_empty())
            .then(|| graph.read(1).map(|read| read.target.view))
            .transpose()?;
        self.prepare_commands(
            context,
            record,
            batches,
            DrawPass::Reflectance(record.samples),
            (scene_color, None),
            false,
        )?;
        let bindings = self
            .color_bindings
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D reflectance replay requires its view bindings",
            ))?;
        let mut raster = begin_raster_pass(
            context.encoder,
            LABEL,
            &attachments(graph)?,
            Some(depth_attachment(
                graph.read(0)?.target.view,
                None,
                wgpu::StoreOp::Store,
            )),
        );
        set_viewport(&mut raster, record.view.viewport);
        raster.set_bind_group(1, &record.data.geometry, &[]);
        let mut draws = 0;
        for (command, batch) in self.commands.iter().zip(batches) {
            raster.set_bind_group(0, bindings.material_view(command.view_tier)?, &[]);
            draws += command.draw(&mut raster, record.scene, batch.instances.clone());
        }
        drop(raster);
        self.commands.clear();
        context.record_draw_calls(draws);
        Ok(())
    }

    pub(super) fn resolve_reflectance(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &nara_render_core::ExtractedView,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let device = context.device;
        let pipeline = self.reflectance_resolve.get_or_insert_with(|| {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(LABEL),
                source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::SSR_RESOLVE.into()),
            });
            RasterPipeline {
                vertex: (&shader, "vs_main"),
                ..RasterPipeline::fullscreen(
                    LABEL,
                    &shader,
                    "fs_main",
                    &[FORMAT; 3].map(|format| Some(format.into())),
                )
            }
            .create(device)
        });
        let entries = [0, 1, 2, 3].map(|binding| -> Result<_, WgpuRenderError> {
            Ok(texture_binding(
                binding,
                graph.read(binding as usize)?.target.view,
            ))
        });
        let [depth, surface, f0, environment] = entries;
        let group = bind_group(
            device,
            LABEL,
            &pipeline.get_bind_group_layout(0),
            &[depth?, surface?, f0?, environment?],
        );
        let mut pass = begin_raster_pass(context.encoder, LABEL, &attachments(graph)?, None);
        set_viewport(&mut pass, view.viewport);
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }
}

fn attachments(
    graph: GraphPass<'_>,
) -> Result<[Option<wgpu::RenderPassColorAttachment<'_>>; 3], WgpuRenderError> {
    let [surface, f0, environment] = [0, 1, 2].map(|index| -> Result<_, WgpuRenderError> {
        Ok(color_attachment(
            graph.write(index)?.target.view,
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            None,
        ))
    });
    Ok([surface?, f0?, environment?])
}
