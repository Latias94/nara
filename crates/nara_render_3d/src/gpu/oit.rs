use crate::gpu::bindings;
use std::collections::HashMap;

use nara_render_core::ViewportRect;
use nara_render_core::gpu::{
    BindGroupKind, GraphTexture, RasterPipeline, RenderPassContext, RenderTargetView,
    bind_group_with_kind, color_attachment, sampler_binding, texture_binding,
};

pub(super) const ACCUM_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
pub(super) const REVEAL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R16Float;
const LABEL: &str = "3d.oit_composite";

pub(super) struct Composite {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

impl Composite {
    fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        format: wgpu::TextureFormat,
        samples: u32,
    ) -> Self {
        let shader = bindings::shader(device, LABEL, nara_pbr_shader::builtin::OIT_COMPOSITE());
        let targets = [Some(wgpu::ColorTargetState {
            format,
            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
            write_mask: wgpu::ColorWrites::ALL,
        })];
        let pipeline = RasterPipeline {
            samples,
            cache,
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

#[derive(Default)]
pub(super) struct OitComposite {
    pipelines: HashMap<(wgpu::TextureFormat, u32), Composite>,
}

impl OitComposite {
    pub(super) fn composite(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        format: wgpu::TextureFormat,
        samples: u32,
    ) -> (&Composite, bool) {
        let mut hit = true;
        let pipeline = self.pipelines.entry((format, samples)).or_insert_with(|| {
            hit = false;
            Composite::new(device, cache, format, samples)
        });
        (pipeline, hit)
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        viewport: ViewportRect,
        (accum, reveal): (GraphTexture<'_>, GraphTexture<'_>),
        (color, resolve): (RenderTargetView<'_>, Option<RenderTargetView<'_>>),
        samples: u32,
    ) {
        let device = context.device;
        let (composite, _) =
            self.composite(device, context.pipeline_cache(), color.format, samples);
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
        let resolve = resolve.map(|output| (output.view, wgpu::StoreOp::Discard));
        let target = color_attachment(color.view, wgpu::LoadOp::Load, resolve);
        bindings::fullscreen(
            context,
            LABEL,
            viewport,
            &composite.pipeline,
            &group,
            &[target],
        );
    }
}
