use nara_render_core::gpu::{
    GraphPass, RenderPassContext, WgpuRenderError, begin_raster_pass, bind_group, color_attachment,
    depth_attachment, texture_binding,
};

use crate::MsaaSamples;

use super::{DeviceData, DrawPass, ViewRecord, pipeline::RasterPipeline, set_viewport};

pub(super) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const LABEL: &str = "nara_3d_reflectance";

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SurfaceReplay {
    Reflectance,
    Normals,
}

impl SurfaceReplay {
    pub(super) const fn target_count(self) -> usize {
        match self {
            Self::Reflectance => 3,
            Self::Normals => 1,
        }
    }

    fn load(self, preserve: bool) -> wgpu::LoadOp<wgpu::Color> {
        if self == Self::Normals && preserve {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        }
    }
}

impl DeviceData {
    pub(super) fn record_surface_replay(
        &mut self,
        context: &mut RenderPassContext<'_>,
        record: ViewRecord<'_>,
        graph: GraphPass<'_>,
        output: SurfaceReplay,
    ) -> Result<(), WgpuRenderError> {
        let batches = record.batches.all_opaque();
        let scene_color = (!record.batches.scene_color_opaque().is_empty())
            .then(|| graph.read(1).map(|read| read.target.view))
            .transpose()?;
        self.prepare_commands(
            context,
            record,
            batches,
            DrawPass::SurfaceReplay(record.samples, output),
            (scene_color, None),
            false,
        )?;
        let bindings = self
            .color_bindings
            .as_mut()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D surface replay requires its view bindings",
            ))?;
        bindings.prepare(
            context,
            &self.pipelines,
            record,
            self.commands.iter().map(|command| command.view),
        )?;
        let attachments = attachments(
            graph,
            output,
            output.load(record.samples == MsaaSamples::Off),
        )?;
        let mut raster = begin_raster_pass(
            context.encoder,
            LABEL,
            &attachments[..output.target_count()],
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
            raster.set_bind_group(0, bindings.groups.get(command.view)?, &[]);
            draws += command.draw(&mut raster, record.scene, batch.instances.clone());
        }
        drop(raster);
        self.commands.clear();
        context.record_draw_calls(draws);
        Ok(())
    }

    pub(super) fn resolve_surface_replay(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &nara_render_core::ExtractedView,
        graph: GraphPass<'_>,
        output: SurfaceReplay,
    ) -> Result<(), WgpuRenderError> {
        let device = context.device;
        let count = output.target_count();
        let pipeline = self.surface_replay_resolve[output as usize].get_or_insert_with(|| {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(LABEL),
                source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::SSR_RESOLVE.into()),
            });
            let targets = [
                Some(FORMAT.into()),
                Some(FORMAT.into()),
                Some(FORMAT.into()),
            ];
            let fragment = match output {
                SurfaceReplay::Reflectance => "fs_main",
                SurfaceReplay::Normals => "fs_normal",
            };
            RasterPipeline {
                vertex: (&shader, "vs_main"),
                ..RasterPipeline::fullscreen(LABEL, &shader, fragment, &targets[..count])
            }
            .create(device)
        });
        let depth = texture_binding(0, graph.read(0)?.target.view);
        let mut entries = [depth.clone(), depth.clone(), depth.clone(), depth];
        for (index, entry) in entries.iter_mut().enumerate().take(count + 1).skip(1) {
            *entry = texture_binding(index as u32, graph.read(index)?.target.view);
        }
        let group = bind_group(
            device,
            LABEL,
            &pipeline.get_bind_group_layout(0),
            &entries[..=count],
        );
        let attachments = attachments(graph, output, output.load(true))?;
        let mut pass = begin_raster_pass(context.encoder, LABEL, &attachments[..count], None);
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
    output: SurfaceReplay,
    load: wgpu::LoadOp<wgpu::Color>,
) -> Result<[Option<wgpu::RenderPassColorAttachment<'_>>; 3], WgpuRenderError> {
    let mut attachments = [None, None, None];
    for (index, attachment) in attachments
        .iter_mut()
        .take(output.target_count())
        .enumerate()
    {
        *attachment = color_attachment(graph.write(index)?.target.view, load, None);
    }
    Ok(attachments)
}
