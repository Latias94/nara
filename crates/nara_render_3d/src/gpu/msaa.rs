use std::sync::Arc;

use nara_render_core::gpu::{
    PooledTextureDescriptor, RenderPassContext, RenderPipelineCache, TextureLease, WgpuRenderError,
};

use crate::MsaaSamples;

use super::pipeline::DEPTH_FORMAT;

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
                source: wgpu::ShaderSource::Wgsl(include_str!("msaa.wgsl").into()),
            }),
            seeds: RenderPipelineCache::new(device, 4),
            resolve_depth: None,
        }
    }

    pub(super) fn color(
        &mut self,
        context: &mut RenderPassContext<'_>,
        load: bool,
        frame: u64,
    ) -> Result<Arc<TextureLease>, WgpuRenderError> {
        let target = context.target;
        let color = context.transient_texture(PooledTextureDescriptor {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            sample_count: MsaaSamples::X4.count(),
            ..PooledTextureDescriptor::target(target.extent, target.format)
        })?;
        if load {
            let (pipeline, ()) = self
                .seeds
                .get_or_try_create(target.format, frame, |device| {
                    Ok((
                        create_pipeline(device, &self.shader, Some(target.format)),
                        (),
                    ))
                })?;
            let binding = source_binding(context.device, &pipeline, 0, target.view);
            let mut pass = context
                .encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("nara_3d_msaa_load"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: color.target().view,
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
        }
        Ok(color)
    }

    pub(super) fn resolve_depth(
        &mut self,
        context: &mut RenderPassContext<'_>,
        depth: &TextureLease,
    ) -> Result<Arc<TextureLease>, WgpuRenderError> {
        let target = context.transient_texture(PooledTextureDescriptor {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            ..PooledTextureDescriptor::target(context.target.extent, DEPTH_FORMAT)
        })?;
        let pipeline = self
            .resolve_depth
            .get_or_insert_with(|| create_pipeline(context.device, &self.shader, None));
        let binding = source_binding(context.device, pipeline, 1, depth.target().view);
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nara_3d_msaa_resolve_depth"),
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: target.target().view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        Ok(target)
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
