use std::collections::HashMap;

use super::post_process::{
    CanvasViewport,
    pipeline::{bind_group, binding, create_fullscreen_pipeline},
};

use crate::{Color, ViewportRect, WorldCanvasFrame, shader::builtin::CANVAS};

use super::{RenderPassContext, WgpuRenderError, premultiplied_clear_color};

#[derive(Default)]
pub(super) struct CanvasPipelines {
    bindings: super::ResidencyBindGroupCache<(
        wgpu::RenderPipeline,
        wgpu::Buffer,
        Option<wgpu::TextureView>,
    )>,
    composite: HashMap<(wgpu::TextureFormat, bool), wgpu::RenderPipeline>,
    clear: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
}

impl CanvasPipelines {
    pub(super) fn begin_frame(&mut self) {
        self.bindings.begin_frame();
    }

    pub(super) fn composite(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: super::GraphTexture<'_>,
        canvas: Option<WorldCanvasFrame>,
    ) -> Result<(), WgpuRenderError> {
        let linear =
            canvas.is_some_and(|c| c.canvas().sampling() == crate::DisplaySampling::Linear);
        let pipeline = self
            .composite
            .entry((context.target.format, linear))
            .or_insert_with(|| {
                let entry = if linear { "fs_linear" } else { "fs_main" };
                create_pipeline(
                    context.device,
                    context.target.format,
                    entry,
                    context.pipeline_cache(),
                )
            });
        let viewport = canvas.map(CanvasViewport::new);
        let rect = CanvasViewport::target_edges(viewport, context.target.extent);
        let (uniform, allocation) = context.upload_buffer_with_allocation(
            "nara_canvas_rect",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&rect),
        )?;
        use wgpu::BindingResource::{Buffer, TextureView};
        let rect = Buffer(wgpu::BufferBinding {
            buffer: &uniform,
            offset: 0,
            size: wgpu::BufferSize::new(16),
        });
        let binding = self.bindings.optional(
            (
                pipeline.clone(),
                uniform.clone(),
                Some(source.target.view.clone()),
            ),
            [Some(allocation), source.allocation_id],
            || {
                bind_group(
                    context.device,
                    "nara_canvas_source",
                    &pipeline.get_bind_group_layout(0),
                    &[
                        binding(0, TextureView(source.target.view)),
                        binding(1, rect),
                    ],
                )
            },
        );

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

    pub(super) fn clear_viewport(
        &mut self,
        context: &mut RenderPassContext<'_>,
        viewport: ViewportRect,
        color: Color,
        preserve_outside: bool,
    ) -> Result<(), WgpuRenderError> {
        let pipeline = self.clear.entry(context.target.format).or_insert_with(|| {
            create_pipeline(
                context.device,
                context.target.format,
                "fs_clear",
                context.pipeline_cache(),
            )
        });
        let color = premultiplied_clear_color(color);
        let rgba = [
            color.r as f32,
            color.g as f32,
            color.b as f32,
            color.a as f32,
        ];
        let (uniform, allocation) = context.upload_buffer_with_allocation(
            "nara_viewport_clear",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&rgba),
        )?;
        let group = self.bindings.get(
            (pipeline.clone(), uniform.clone(), None),
            &[allocation],
            || {
                bind_group(
                    context.device,
                    "nara_viewport_clear",
                    &pipeline.get_bind_group_layout(0),
                    &[binding(2, uniform.as_entire_binding())],
                )
            },
        );
        let load = if preserve_outside {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        };
        let mut pass = context.begin_color_pass("nara_viewport_clear", load);
        pass.set_scissor_rect(
            viewport.physical_x,
            viewport.physical_y,
            viewport.physical_width,
            viewport.physical_height,
        );
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }
}

fn create_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    fragment_entry: &str,
    cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_canvas_shader"),
        source: wgpu::ShaderSource::Wgsl(CANVAS.into()),
    });
    create_fullscreen_pipeline(
        device,
        "nara_canvas_pipeline",
        None,
        (&shader, "vs_main"),
        (&shader, fragment_entry),
        format.into(),
        cache,
    )
}
