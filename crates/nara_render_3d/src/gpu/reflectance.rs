use nara_render_core::gpu::{GraphPass, RenderPassContext, WgpuRenderError};

use super::{DeviceData, DrawPass, ViewRecord, set_viewport};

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
            scene_color,
            false,
        )?;
        let bindings = self
            .color_bindings
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D reflectance replay requires its view bindings",
            ))?;
        let mut raster = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(LABEL),
                color_attachments: &attachments(graph)?,
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: graph.read(0)?.target.view,
                    depth_ops: None,
                    stencil_ops: None,
                }),
                ..Default::default()
            });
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
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(LABEL),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[
                        Some(FORMAT.into()),
                        Some(FORMAT.into()),
                        Some(FORMAT.into()),
                    ],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            })
        });
        let entries = [0, 1, 2, 3].map(|binding| -> Result<_, WgpuRenderError> {
            Ok(wgpu::BindGroupEntry {
                binding,
                resource: wgpu::BindingResource::TextureView(
                    graph.read(binding as usize)?.target.view,
                ),
            })
        });
        let [depth, surface, f0, environment] = entries;
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(LABEL),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[depth?, surface?, f0?, environment?],
        });
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(LABEL),
                color_attachments: &attachments(graph)?,
                ..Default::default()
            });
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
        Ok(Some(wgpu::RenderPassColorAttachment {
            view: graph.write(index)?.target.view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                store: wgpu::StoreOp::Store,
            },
        }))
    });
    Ok([surface?, f0?, environment?])
}
