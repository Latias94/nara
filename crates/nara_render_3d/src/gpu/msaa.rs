use nara_core::Color;
use nara_render_core::{
    Extent2d, ViewportRect,
    gpu::{
        PooledTextureDescriptor, RenderPassContext, RenderPipelineCache, RenderTargetView,
        WgpuRenderError, begin_color_pass, premultiplied_clear_color,
    },
    shader::builtin::MSAA_DEPTH,
};

use crate::MsaaSamples;

use super::{
    pipeline::{DEPTH_FORMAT, OUTLINE_FORMAT},
    set_viewport,
};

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
    color: RenderPipelineCache<(wgpu::TextureFormat, MsaaSamples)>,
    clear_color: RenderPipelineCache<(wgpu::TextureFormat, MsaaSamples, bool)>,
    resolve_depth: Option<wgpu::RenderPipeline>,
    clear_depth: Option<wgpu::RenderPipeline>,
    clear_outline: Option<wgpu::RenderPipeline>,
}

impl MsaaPipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        Self {
            shader: device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_3d_msaa"),
                source: wgpu::ShaderSource::Wgsl(MSAA_DEPTH.into()),
            }),
            color: RenderPipelineCache::new(device, 4),
            clear_color: RenderPipelineCache::new(device, 8),
            resolve_depth: None,
            clear_depth: None,
            clear_outline: None,
        }
    }

    pub(super) fn prepare_clear_color(
        &mut self,
        context: &mut RenderPassContext<'_>,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        with_depth: bool,
        color: Color,
        frame: u64,
    ) -> Result<(wgpu::RenderPipeline, wgpu::BindGroup), WgpuRenderError> {
        let (pipeline, ()) =
            self.clear_color
                .get_or_try_create((format, samples, with_depth), frame, |device| {
                    Ok((
                        create_color_clear_pipeline(
                            device,
                            &self.shader,
                            format,
                            samples,
                            with_depth,
                        ),
                        (),
                    ))
                })?;
        let linear = premultiplied_clear_color(color);
        let rgba = [
            linear.r as f32,
            linear.g as f32,
            linear.b as f32,
            linear.a as f32,
        ];
        let uniform = context.upload_buffer(
            "nara_3d_viewport_clear_color",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&rgba),
        )?;
        let binding = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_3d_viewport_clear_color"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 2,
                    resource: uniform.as_entire_binding(),
                }],
            });
        Ok((pipeline, binding))
    }

    pub(super) fn clear_viewport_color(
        &mut self,
        context: &mut RenderPassContext<'_>,
        target: RenderTargetView<'_>,
        viewport: ViewportRect,
        color: Color,
        preserve_outside: bool,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let (pipeline, binding) = self.prepare_clear_color(
            context,
            target.format,
            MsaaSamples::Off,
            false,
            color,
            frame,
        )?;
        let load = if preserve_outside {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        };
        let mut pass =
            begin_color_pass(context.encoder, target.view, "nara_3d_clear_viewport", load);
        set_viewport(&mut pass, viewport);
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }

    pub(super) fn copy_color(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: RenderTargetView<'_>,
        color: RenderTargetView<'_>,
        samples: MsaaSamples,
        frame: u64,
    ) -> Result<(), WgpuRenderError> {
        let (pipeline, ()) =
            self.color
                .get_or_try_create((color.format, samples), frame, |device| {
                    Ok((
                        create_pipeline(
                            device,
                            &self.shader,
                            "fs_color",
                            Some(color.format),
                            samples,
                        ),
                        (),
                    ))
                })?;
        let binding = source_binding(context.device, &pipeline, 0, source.view);
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some(if samples == MsaaSamples::X4 {
                    "nara_3d_msaa_seed"
                } else {
                    "nara_3d_scene_color_copy"
                }),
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
        preserve: bool,
    ) {
        let viewport = context.active_view().map(|view| view.viewport);
        let pipeline = self.resolve_depth.get_or_insert_with(|| {
            create_pipeline(
                context.device,
                &self.shader,
                "fs_depth",
                None,
                MsaaSamples::Off,
            )
        });
        let binding = source_binding(context.device, pipeline, 1, depth.view);
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nara_3d_msaa_resolve_depth"),
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: target.view,
                    depth_ops: Some(wgpu::Operations {
                        load: if preserve {
                            wgpu::LoadOp::Load
                        } else {
                            wgpu::LoadOp::Clear(0.0)
                        },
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

    pub(super) fn depth_clear(&mut self, device: &wgpu::Device) -> &wgpu::RenderPipeline {
        self.clear_depth.get_or_insert_with(|| {
            create_pipeline(
                device,
                &self.shader,
                "fs_clear_depth",
                None,
                MsaaSamples::Off,
            )
        })
    }

    /// Removes the previous view's coverage only where the current opaque backdrop replaces it.
    pub(super) fn clear_outline(
        &mut self,
        context: &mut RenderPassContext<'_>,
        target: RenderTargetView<'_>,
        viewport: ViewportRect,
    ) {
        let pipeline = self.clear_outline.get_or_insert_with(|| {
            create_pipeline(
                context.device,
                &self.shader,
                "fs_clear_outline",
                Some(OUTLINE_FORMAT),
                MsaaSamples::Off,
            )
        });
        let mut pass = begin_color_pass(
            context.encoder,
            target.view,
            "nara_3d_outline_clear",
            wgpu::LoadOp::Load,
        );
        set_viewport(&mut pass, viewport);
        pass.set_pipeline(pipeline);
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
    fragment: &'static str,
    color: Option<wgpu::TextureFormat>,
    samples: MsaaSamples,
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
            entry_point: Some(fragment),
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
            count: samples.count(),
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}

fn create_color_clear_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    samples: MsaaSamples,
    with_depth: bool,
) -> wgpu::RenderPipeline {
    let target = Some(wgpu::ColorTargetState {
        format,
        blend: None,
        write_mask: wgpu::ColorWrites::ALL,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nara_3d_viewport_clear_color"),
        layout: None,
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_fullscreen"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_clear_color"),
            compilation_options: Default::default(),
            targets: &[target],
        }),
        primitive: Default::default(),
        depth_stencil: with_depth.then_some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState {
            count: samples.count(),
            ..Default::default()
        },
        multiview_mask: None,
        cache: None,
    })
}
