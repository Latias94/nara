use crate::gpu::bindings;
use std::collections::HashMap;

use nara_render_core::ViewportRect;
use nara_render_core::gpu::{
    BindGroupKind, GraphTexture, RenderPassContext, RenderTargetView, bind_group_with_kind,
    color_attachment, texture_binding,
};

const LABEL: &str = "3d.xray_composite";

pub(super) struct Composite {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

impl Composite {
    fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        format: wgpu::TextureFormat,
        samples: u32,
    ) -> Self {
        let shader = bindings::shader(device, LABEL, crate::shader::builtin::XRAY_COMPOSITE());
        let (pipeline, layout) = super::pso_delivery::Auxiliary::XRayComposite(format, samples)
            .build(device, cache, &shader);
        Self { layout, pipeline }
    }
}

#[derive(Default)]
pub(super) struct XRayComposite {
    pipelines: HashMap<(wgpu::TextureFormat, u32), Composite>,
}

impl XRayComposite {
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
        (xray_color, xray_depth, scene_depth): (
            GraphTexture<'_>,
            GraphTexture<'_>,
            GraphTexture<'_>,
        ),
        (color, resolve): (RenderTargetView<'_>, Option<RenderTargetView<'_>>),
        (samples, resolve_store): (u32, wgpu::StoreOp),
    ) {
        let device = context.device;
        let (composite, _) =
            self.composite(device, context.pipeline_cache(), color.format, samples);
        let base = if samples == 4 { 3 } else { 0 };
        let create = || {
            bind_group_with_kind(
                device,
                BindGroupKind::PostProcess,
                LABEL,
                &composite.layout,
                &[
                    texture_binding(base, xray_color.target.view),
                    texture_binding(base + 1, xray_depth.target.view),
                    texture_binding(base + 2, scene_depth.target.view),
                ],
            )
        };
        let group = match (
            xray_color.allocation_id,
            xray_depth.allocation_id,
            scene_depth.allocation_id,
        ) {
            (Some(c), Some(d), Some(s)) => context.residency_bind_groups().get(
                (composite.layout.clone(), vec![c, d, s]),
                &[c, d, s],
                create,
            ),
            _ => create(),
        };
        let resolve = resolve.map(|output| (output.view, resolve_store));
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
