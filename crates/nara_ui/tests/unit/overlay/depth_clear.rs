use super::*;
use nara_render_core::{
    gpu::{PooledTextureDescriptor, RenderViewPass, ViewGraph},
    graph::PassId,
};

pub(super) struct DepthClear;

impl RenderViewPass for DepthClear {
    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        let depth = graph.transient(
            nara_render_core::gpu::GraphResourceKey::new("test.world-ui", "depth"),
            PooledTextureDescriptor {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                ..PooledTextureDescriptor::target(graph.extent(), wgpu::TextureFormat::Depth32Float)
            },
        );
        let id = PassId("test.world-ui.clear");
        if matches!(view.load, ViewLoadOp::Clear(_)) {
            let color = graph.next_version(graph.scene_color());
            graph.add_pass(
                id,
                nara_render_core::gpu::ViewStepId::new("depth_clear"),
                &[],
                &[depth, color],
            );
            graph.set_scene_color(color);
        } else {
            graph.add_pass(
                id,
                nara_render_core::gpu::ViewStepId::new("depth_clear"),
                &[],
                &[depth],
            );
        }
        graph.set_view_depth(depth);
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        _: nara_render_core::gpu::ViewStepId,
        pass: nara_render_core::gpu::ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let depth = pass
            .write(nara_render_core::gpu::GraphResourceKey::new(
                "test.world-ui",
                "depth",
            ))?
            .target;
        let color = if matches!(view.load, ViewLoadOp::Clear(_)) {
            Some(wgpu::RenderPassColorAttachment {
                view: pass
                    .write(nara_render_core::gpu::GraphResourceKey::SCENE_COLOR)?
                    .target
                    .view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })
        } else {
            None
        };
        let _pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("test.world-ui.clear"),
                color_attachments: &[color],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth.view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
        Ok(())
    }
}
