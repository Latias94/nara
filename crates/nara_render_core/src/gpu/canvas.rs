use std::collections::HashMap;

use super::post_process::CanvasViewport;

use crate::{WorldCanvasFrame, shader::builtin::CANVAS};

use super::{RenderPassContext, WgpuRenderError, premultiplied_clear_color};

#[derive(Default)]
pub(super) struct CanvasPipelines(HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>);

impl CanvasPipelines {
    pub(super) fn composite(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: &wgpu::TextureView,
        canvas: Option<WorldCanvasFrame>,
    ) -> Result<(), WgpuRenderError> {
        let pipeline = self
            .0
            .entry(context.target.format)
            .or_insert_with(|| create_pipeline(context.device, context.target.format));
        let viewport = canvas.map(CanvasViewport::new);
        let rect = viewport.map_or(
            [
                0.0,
                0.0,
                context.target.extent.width as f32,
                context.target.extent.height as f32,
            ],
            CanvasViewport::edges,
        );
        let uniform = context.upload_buffer(
            "nara_canvas_rect",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&rect),
        )?;
        let binding = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_canvas_source"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(source),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &uniform,
                            offset: 0,
                            size: wgpu::BufferSize::new(16),
                        }),
                    },
                ],
            });

        let clear = canvas.map_or(wgpu::Color::TRANSPARENT, |canvas| {
            premultiplied_clear_color(canvas.bar_color())
        });
        let mut pass =
            context.begin_color_pass("nara_canvas_composite", wgpu::LoadOp::Clear(clear));
        if viewport.is_none_or(|viewport| viewport.apply(&mut pass)) {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &binding, &[]);
            pass.draw(0..3, 0..1);
            drop(pass);
            context.record_draw_calls(1);
        }
        Ok(())
    }
}

fn create_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_canvas_shader"),
        source: wgpu::ShaderSource::Wgsl(CANVAS.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nara_canvas_pipeline"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}
