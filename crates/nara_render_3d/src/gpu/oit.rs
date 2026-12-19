use nara_render_core::gpu::{
    BindGroupKind, RasterPipeline, RenderPassContext, ViewPassResources, WgpuRenderError,
    begin_raster_pass, bind_group_with_kind, color_attachment, sampler_binding, texture_binding,
};

use super::{DeviceData, ExtractedView, MsaaSamples, schedule::texture, set_viewport};

pub(super) const ACCUM_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
pub(super) const REVEAL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R16Float;
const LABEL: &str = "3d.oit_composite";

pub(super) struct Composite {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

impl Composite {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat, samples: u32) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(LABEL),
            source: wgpu::ShaderSource::Wgsl(nara_pbr_shader::builtin::OIT_COMPOSITE().into()),
        });
        let targets = [Some(wgpu::ColorTargetState {
            format,
            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
            write_mask: wgpu::ColorWrites::ALL,
        })];
        let pipeline = RasterPipeline {
            samples,
            ..RasterPipeline::fullscreen(LABEL, &shader, "fs_composite", &targets)
        }
        .create(device);
        Self {
            layout: pipeline.get_bind_group_layout(0),
            pipeline,
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some(LABEL),
                ..Default::default()
            }),
        }
    }
}

impl DeviceData {
    pub(super) fn record_oit_composite(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        graph: ViewPassResources<'_>,
        samples: MsaaSamples,
    ) -> Result<(), WgpuRenderError> {
        let accum = graph.read(texture::OIT_ACCUM)?;
        let reveal = graph.read(texture::OIT_REVEAL)?;
        let color = graph.write(texture::COLOR)?.target;
        let device = context.device;
        let composite = self
            .oit
            .entry((color.format, samples.count()))
            .or_insert_with(|| Composite::new(device, color.format, samples.count()));
        let create = || {
            bind_group_with_kind(
                device,
                BindGroupKind::PostProcess,
                LABEL,
                &composite.layout,
                &[
                    texture_binding(0, accum.target.view),
                    texture_binding(1, reveal.target.view),
                    sampler_binding(2, &composite.sampler),
                ],
            )
        };
        let group = match (accum.allocation_id, reveal.allocation_id) {
            (Some(a), Some(r)) => context.residency_bind_groups().get(
                (composite.layout.clone(), vec![a, r]),
                &[a, r],
                create,
            ),
            _ => create(),
        };
        let resolve = graph
            .has_write(texture::RESOLVE_COLOR)
            .then(|| graph.write(texture::RESOLVE_COLOR))
            .transpose()?
            .map(|output| (output.target.view, wgpu::StoreOp::Discard));
        let target = color_attachment(color.view, wgpu::LoadOp::Load, resolve);
        let mut pass = begin_raster_pass(context.encoder, LABEL, &[target], None);
        set_viewport(&mut pass, view.viewport);
        pass.set_pipeline(&composite.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }
}
