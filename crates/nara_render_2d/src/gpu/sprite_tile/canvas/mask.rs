use super::super::{
    DrawGeometry, Projection, geometry,
    pipeline::{CutoffMode, UniformBindings},
};
use super::{MaskDraw, PreparedView, stencil_state};
use crate::shader::builtin::{SPRITE_MASK_2D, SPRITE_QUAD};
use nara_render_core::gpu::{GpuContext, WgpuRenderError};

/// Reuse the sprite vertex transform, atlas coordinates and sampler. Normal
/// streams have the same quad prefix but a larger per-instance stride.
pub(super) struct SpriteStencil {
    pipelines: [wgpu::RenderPipeline; 2],
    layout: wgpu::BindGroupLayout,
    thresholds: Vec<wgpu::BindGroup>,
    cutoff_bytes: u64,
}

impl SpriteStencil {
    pub(super) fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        textures: &wgpu::BindGroupLayout,
        format: wgpu::TextureFormat,
    ) -> Self {
        let label = Some("nara.2d.sprite_mask");
        let vertex = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label,
            source: wgpu::ShaderSource::Wgsl(SPRITE_QUAD().into()),
        });
        let fragment = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label,
            source: wgpu::ShaderSource::Wgsl(SPRITE_MASK_2D().into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label,
            entries: &threshold_entries(),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label,
            bind_group_layouts: &[Some(textures), Some(&layout)],
            immediate_size: 0,
        });
        let mut stencil = stencil_state(format, true);
        stencil.stencil.front.pass_op = wgpu::StencilOperation::Replace;
        stencil.stencil.back = stencil.stencil.front;
        let mode = CutoffMode::for_backend(device.adapter_info().backend);
        let cutoff = mode.layout(Projection::Clip);
        let pipelines = vertex_layouts().map(|buffer| {
            GpuContext::create_render_pipeline(
                device,
                &wgpu::RenderPipelineDescriptor {
                    label,
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &vertex,
                        entry_point: Some("vs_main"),
                        compilation_options: Default::default(),
                        buffers: &[Some(buffer), Some(cutoff.clone())],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &fragment,
                        entry_point: Some("fs_main"),
                        compilation_options: Default::default(),
                        targets: &[],
                    }),
                    depth_stencil: Some(stencil.clone()),
                    primitive: Default::default(),
                    multisample: Default::default(),
                    multiview_mask: None,
                    cache,
                },
            )
        });
        Self {
            pipelines,
            layout,
            thresholds: Vec::new(),
            cutoff_bytes: mode.span(Projection::Clip) as u64 * 4,
        }
    }

    pub(super) fn clear(&mut self) {
        self.thresholds.clear();
    }

    pub(super) fn prepare(
        &mut self,
        device: &wgpu::Device,
        writers: &[MaskDraw],
        channel: u8,
        prepared: &PreparedView,
        bindings: &mut UniformBindings,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        self.thresholds.clear();
        for writer in writers.iter().filter(|w| w.channel == channel) {
            let buffer = prepared
                .canvas_uniforms
                .as_ref()
                .ok_or(WgpuRenderError::Capacity("missing sprite mask thresholds"))?;
            self.thresholds.push(bindings.bind(
                device,
                &self.layout,
                buffer.binding(writer.offset, 4),
                &[],
                frame,
            ));
        }
        Ok(())
    }

    pub(super) fn draw(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        writers: &[MaskDraw],
        channel: u8,
        cutoffs: &wgpu::Buffer,
    ) -> Result<usize, WgpuRenderError> {
        pass.set_vertex_buffer(1, cutoffs.slice(..self.cutoff_bytes));
        nara_render_core::gpu::insert_render_pass_marker(pass, "nara.2d.sprite_mask.write");
        for (writer, threshold) in writers
            .iter()
            .filter(|w| w.channel == channel)
            .zip(&self.thresholds)
        {
            let DrawGeometry::Quads(buffer) = &writer.draw.geometry else {
                continue;
            };
            pass.set_pipeline(&self.pipelines[usize::from(writer.normal)]);
            pass.set_bind_group(
                0,
                writer
                    .draw
                    .texture
                    .as_ref()
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "missing sprite mask alpha texture",
                    ))?,
                &[],
            );
            pass.set_bind_group(1, threshold, &[]);
            pass.set_vertex_buffer(0, buffer.slice(..));
            pass.draw(0..6, writer.draw.instances.clone());
        }
        Ok(self.thresholds.len())
    }
}

pub(super) fn threshold_entries() -> [wgpu::BindGroupLayoutEntry; 1] {
    use nara_render_core::gpu::LayoutEntries;
    LayoutEntries(wgpu::ShaderStages::FRAGMENT).sequential([LayoutEntries::uniform::<f32>(false)])
}

pub(super) fn vertex_layouts() -> [wgpu::VertexBufferLayout<'static>; 2] {
    [geometry::vertex_layout(), geometry::normal_vertex_layout()]
}
