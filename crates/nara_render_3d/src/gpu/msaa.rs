use nara_render_core::{
    Extent2d,
    gpu::{
        PooledTextureDescriptor, RenderPassContext, RenderPipelineCache, RenderTargetView,
        WgpuRenderError,
    },
    shader::builtin::MSAA_DEPTH,
};

use crate::MsaaSamples;

use super::{pipeline::DEPTH_FORMAT, set_viewport};

pub(super) const fn color_descriptor(
    extent: Extent2d,
    format: wgpu::TextureFormat,
) -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        sample_count: MsaaSamples::X4.count(),
        ..PooledTextureDescriptor::target(extent, format)
    }
}

pub(super) struct MsaaPipelines {
    shader: wgpu::ShaderModule,
    seeds: RenderPipelineCache<wgpu::TextureFormat>,
    resolve_depth: Option<wgpu::RenderPipeline>,
}

impl MsaaPipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        Self {
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_3d_msaa"),
                source: wgpu::ShaderSource::Wgsl(MSAA_DEPTH.into()),
            }),
            seeds: RenderPipelineCache::new(device, 4),
            resolve_depth: None,
        }
    }

    pub(super) fn seed(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: RenderTargetView<'_>,
        color: RenderTargetView<'_>,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let (pipeline, ()) = self
            .seeds
            .get_or_try_create(color.format, frame, |device| {
                Ok((
                    create_pipeline(device, &self.shader, Some(color.format)),
                    (),
                ))
            })?;
        let binding = source_binding(context.device, &pipeline, 0, source.view);
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nara_3d_msaa_seed"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: color.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }

    pub(super) fn resolve_depth(
        &mut self,
        context: &mut RenderPassContext<'_>,
        depth: RenderTargetView<'_>,
        target: RenderTargetView<'_>,
    ) {
        let viewport = context.active_view().map(|view| view.viewport);
        let pipeline = self
            .resolve_depth
            .get_or_insert_with(|| create_pipeline(context.device, &self.shader, None));
        let binding = source_binding(context.device, pipeline, 1, depth.view);
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nara_3d_msaa_resolve_depth"),
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: target.view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
        if let Some(viewport) = viewport {
            set_viewport(&mut pass, viewport);
        }
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
    }
}

fn source_binding(
    device: &wgpu::Device,
    pipeline: &wgpu::RenderPipeline,
    binding: u32,
    view: &wgpu::TextureView,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("nara_3d_msaa_source"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding,
            resource: wgpu::BindingResource::TextureView(view),
        }],
    })
}

fn create_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    color: Option<wgpu::TextureFormat>,
) -> wgpu::RenderPipeline {
    let targets = color.map(|format| {
        Some(wgpu::ColorTargetState {
            format,
            blend: None,
            write_mask: wgpu::ColorWrites::ALL,
        })
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nara_3d_msaa"),
        layout: None,
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_fullscreen"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(if color.is_some() {
                "fs_color"
            } else {
                "fs_depth"
            }),
            compilation_options: Default::default(),
            targets: targets.as_slice(),
        }),
        primitive: Default::default(),
        depth_stencil: color.is_none().then_some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: if color.is_some() {
                MsaaSamples::X4.count()
            } else {
                1
            },
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}
