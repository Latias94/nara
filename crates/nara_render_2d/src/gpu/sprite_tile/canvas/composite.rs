use super::super::view_pass::texture;
use std::mem::size_of;

use nara_core::Color;
use nara_render_core::{
    ExtractedView, ViewLoadOp,
    gpu::{
        RenderPassContext, RenderPipelineCache, RenderTargetView, ViewPassResources,
        WgpuRenderError, begin_color_pass, premultiplied_clear_color,
    },
};
use nara_render_data::CanvasBlendMode2d;

use crate::{
    shader::builtin::{CANVAS_COMPOSITE_2D, CLIP_MASK_2D},
    sprite_render::clip::Mask,
};

use super::super::{
    PreparedView,
    draw::{RasterClip, draw_list},
    pipeline::UniformBindings,
};
use super::{
    CanvasCommands, CanvasView, Command, CompositeUniform, MAX_CANVAS_GROUP_DEPTH, STENCIL_FORMAT,
    Scope,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum CompositeBlend {
    Normal,
    Additive,
    MultiplyBackdrop,
    MultiplySource,
}

pub(in super::super) struct CanvasComposite {
    textures: wgpu::BindGroupLayout,
    shader: wgpu::ShaderModule,
    layout: wgpu::BindGroupLayout,
    pipelines: RenderPipelineCache<(wgpu::TextureFormat, CompositeBlend)>,
    bindings: UniformBindings,
    stencil: Option<StencilWriter>,
    frame: u64,
}

impl CanvasComposite {
    pub(in super::super) fn new(
        device: &wgpu::Device,
        frame: u64,
        textures: &wgpu::BindGroupLayout,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara.2d.canvas"),
            source: wgpu::ShaderSource::Wgsl(CANVAS_COMPOSITE_2D().into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara.2d.canvas"),
            entries: &composite_entries(),
        });
        Self {
            textures: textures.clone(),
            shader,
            layout,
            pipelines: RenderPipelineCache::new(device, 16),
            bindings: UniformBindings::default(),
            stencil: None,
            frame,
        }
    }

    pub(in super::super) fn prune(&mut self, frame: u64) {
        self.frame = frame;
        self.bindings.prune(frame);
    }

    pub(in super::super) fn record(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        pass: ViewPassResources<'_>,
        view: &ExtractedView,
        canvas: &CanvasView,
        prepared: &PreparedView,
    ) -> Result<(), WgpuRenderError> {
        let mut targets = [pass.write(texture::SCENE)?.target; MAX_CANVAS_GROUP_DEPTH + 1];
        for (index, target) in targets
            .iter_mut()
            .enumerate()
            .take(canvas.depth + 1)
            .skip(1)
        {
            *target = pass.write(texture::CANVAS_GROUP.indexed(index - 1))?.target;
        }
        let stencil = canvas
            .stencil
            .then(|| pass.write(texture::STENCIL).map(|bound| bound.target.view))
            .transpose()?;
        let snapshot = (!canvas.copies.is_empty())
            .then(|| {
                pass.write(texture::BACK_BUFFER)
                    .map(|bound| bound.target.view.texture())
            })
            .transpose()?;
        let mut recorder = CanvasRecorder {
            snapshot,
            ctx,
            view: *view,
            targets: &targets,
            stencil,
            mask: None,
            canvas,
            commands: &prepared.canvas_commands,
            prepared,
        };
        self.scope(&mut recorder, 0, 0, view.load)
    }

    fn scope(
        &mut self,
        recorder: &mut CanvasRecorder<'_, '_>,
        scope: usize,
        depth: usize,
        load: ViewLoadOp,
    ) -> Result<(), WgpuRenderError> {
        let target = recorder.targets[depth];
        if let ViewLoadOp::Clear(color) = load {
            drop(begin_color_pass(
                recorder.ctx.encoder,
                target.view,
                "nara.2d.canvas_clear",
                wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
            ));
        }
        let view = ExtractedView {
            load: ViewLoadOp::Load,
            ..recorder.view
        };
        let commands = &recorder.commands.scopes[scope];
        for command in &commands.commands {
            match command {
                Command::Copy => {
                    let snapshot = recorder
                        .snapshot
                        .ok_or(WgpuRenderError::InvalidTarget("missing 2D back buffer"))?;
                    let viewport = view.viewport;
                    let mut source = target.view.texture().as_image_copy();
                    source.origin = wgpu::Origin3d {
                        x: viewport.physical_x,
                        y: viewport.physical_y,
                        z: 0,
                    };
                    nara_render_core::gpu::insert_encoder_marker(
                        recorder.ctx.encoder,
                        "nara.2d.back_buffer.copy",
                    );
                    recorder.ctx.encoder.copy_texture_to_texture(
                        source,
                        snapshot.as_image_copy(),
                        snapshot.size(),
                    );
                }
                Command::Draws(clip, range) => {
                    let draws = &commands.draws[range.clone()];
                    if let Some(stencil) = recorder.stencil
                        && recorder.mask != Some((clip.view.mask, clip.receiver))
                    {
                        let writer = self.stencil.get_or_insert_with(|| {
                            StencilWriter::new(recorder.ctx.device, recorder.ctx.pipeline_cache())
                        });
                        writer.write(
                            recorder,
                            stencil,
                            *clip,
                            &self.textures,
                            (&mut self.bindings, self.frame),
                        )?;
                        recorder.mask = Some((clip.view.mask, clip.receiver));
                    }
                    let clip = RasterClip {
                        scissor: clip.view.scissor,
                        stencil: recorder.stencil,
                    };
                    draw_list(
                        recorder.ctx.encoder,
                        target,
                        &view,
                        recorder.prepared,
                        draws,
                        None,
                        clip,
                    )?;
                    recorder.ctx.record_draw_calls(draws.len());
                    recorder.ctx.record_world_instances(
                        draws.iter().map(|draw| draw.instances.len()).sum(),
                    );
                }
                Command::Composite(child) if recorder.commands.scopes[*child].used => {
                    self.scope(
                        recorder,
                        *child,
                        depth + 1,
                        ViewLoadOp::Clear(Color::TRANSPARENT),
                    )?;
                    self.composite(
                        recorder,
                        target,
                        recorder.targets[depth + 1],
                        &recorder.canvas.scopes[*child - 1],
                    )?;
                }
                Command::Composite(_) => {}
            }
        }
        Ok(())
    }

    fn composite(
        &mut self,
        recorder: &mut CanvasRecorder<'_, '_>,
        target: RenderTargetView<'_>,
        source: RenderTargetView<'_>,
        scope: &Scope,
    ) -> Result<(), WgpuRenderError> {
        let uniform = recorder.uniform::<CompositeUniform>(scope.offset)?;
        let ctx = &mut *recorder.ctx;
        let viewport = recorder.view.viewport;
        let binding = self.bindings.bind(
            ctx.device,
            &self.layout,
            uniform,
            vec![(1, source.view.clone())],
            self.frame,
        );
        let modes: &[CompositeBlend] = match scope.blend {
            CanvasBlendMode2d::Normal => &[CompositeBlend::Normal],
            CanvasBlendMode2d::Additive => &[CompositeBlend::Additive],
            CanvasBlendMode2d::Multiply => &[
                CompositeBlend::MultiplyBackdrop,
                CompositeBlend::MultiplySource,
            ],
        };
        let pipeline_cache = ctx.pipeline_cache();
        let mut pass = begin_color_pass(
            ctx.encoder,
            target.view,
            "nara.2d.canvas_composite",
            wgpu::LoadOp::Load,
        );
        pass.set_viewport(
            viewport.physical_x as f32,
            viewport.physical_y as f32,
            viewport.physical_width as f32,
            viewport.physical_height as f32,
            0.0,
            1.0,
        );
        scope.parent.clip.scissor.apply(&mut pass);
        pass.set_bind_group(0, &binding, &[]);
        for &mode in modes {
            let (pipeline, ()) =
                self.pipelines
                    .get_or_try_create((target.format, mode), self.frame, |device| {
                        Ok((
                            create_pipeline(
                                device,
                                pipeline_cache,
                                &self.shader,
                                &self.layout,
                                target.format,
                                mode,
                            ),
                            (),
                        ))
                    })?;
            pass.set_pipeline(&pipeline);
            pass.draw(0..3, 0..1);
        }
        drop(pass);
        ctx.record_draw_calls(modes.len());
        Ok(())
    }
}

struct CanvasRecorder<'a, 'gpu> {
    ctx: &'a mut RenderPassContext<'gpu>,
    view: ExtractedView,
    targets: &'a [RenderTargetView<'a>],
    stencil: Option<&'a wgpu::TextureView>,
    snapshot: Option<&'a wgpu::Texture>,
    mask: Option<(
        Option<usize>,
        Option<nara_render_data::SpriteMaskReceiver2d>,
    )>,
    canvas: &'a CanvasView,
    commands: &'a CanvasCommands,
    prepared: &'a PreparedView,
}

impl<'a> CanvasRecorder<'a, '_> {
    fn uniform<T>(&self, offset: u64) -> Result<wgpu::BufferBinding<'a>, WgpuRenderError> {
        let buffer = self
            .prepared
            .canvas_uniforms
            .as_ref()
            .ok_or(WgpuRenderError::Capacity("missing canvas uniforms"))?;
        Ok(wgpu::BufferBinding {
            buffer,
            offset,
            size: wgpu::BufferSize::new(size_of::<T>() as u64),
        })
    }
}

struct StencilWriter {
    sprites: Option<super::mask::SpriteStencil>,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    groups: Vec<wgpu::BindGroup>,
}

impl StencilWriter {
    fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara.2d.clip_mask"),
            source: wgpu::ShaderSource::Wgsl(CLIP_MASK_2D().into()),
        });
        let pipeline = nara_render_core::gpu::GpuContext::create_render_pipeline(
            device,
            &wgpu::RenderPipelineDescriptor {
                label: Some("nara.2d.clip_mask"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[],
                }),
                depth_stencil: Some(stencil_state(true)),
                primitive: Default::default(),
                multisample: Default::default(),
                multiview_mask: None,
                cache,
            },
        );
        let layout = pipeline.get_bind_group_layout(0);
        Self {
            sprites: None,
            pipeline,
            layout,
            groups: Vec::new(),
        }
    }

    fn write(
        &mut self,
        recorder: &mut CanvasRecorder<'_, '_>,
        stencil: &wgpu::TextureView,
        clip: super::Clip,
        textures: &wgpu::BindGroupLayout,
        (bindings, frame): (&mut UniformBindings, u64),
    ) -> Result<(), WgpuRenderError> {
        let mut mask = clip.view.mask;
        let inside = clip
            .receiver
            .is_some_and(|r| r.mode == nara_render_data::SpriteMaskMode::KeepInside);
        if let Some(receiver) = clip.receiver {
            let sprites = self.sprites.get_or_insert_with(|| {
                super::mask::SpriteStencil::new(
                    recorder.ctx.device,
                    recorder.ctx.pipeline_cache(),
                    textures,
                )
            });
            sprites.prepare(
                recorder.ctx.device,
                &recorder.commands.writers,
                receiver.channel,
                recorder.prepared,
                bindings,
                frame,
            )?;
        }
        self.groups.clear();
        while let Some(index) = mask {
            let entry = &recorder.canvas.masks[index];
            let uniform = recorder.uniform::<Mask>(entry.offset)?;
            self.groups.push(bindings.bind(
                recorder.ctx.device,
                &self.layout,
                uniform,
                Vec::new(),
                frame,
            ));
            mask = entry.parent;
        }
        // Build the channel union (or its complement), then intersect it with
        // every ancestor clip. Unmasked runs start with full coverage.
        let ctx = &mut *recorder.ctx;
        let viewport = recorder.view.viewport;
        let mut pass = ctx.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("nara.2d.canvas.stencil"),
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: stencil,
                depth_ops: None,
                stencil_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(u32::from(!inside)),
                    store: wgpu::StoreOp::Store,
                }),
            }),
            ..Default::default()
        });
        pass.set_viewport(
            viewport.physical_x as f32,
            viewport.physical_y as f32,
            viewport.physical_width as f32,
            viewport.physical_height as f32,
            0.0,
            1.0,
        );
        let mut writers = 0;
        if let Some(sprites) = &self.sprites
            && let Some(receiver) = clip.receiver
        {
            pass.set_stencil_reference(u32::from(inside));
            writers = sprites.draw(
                &mut pass,
                &recorder.commands.writers,
                receiver.channel,
                recorder
                    .prepared
                    .cutoffs
                    .as_ref()
                    .ok_or(WgpuRenderError::Capacity(
                        "missing sprite mask cutoff stream",
                    ))?,
            );
        }
        pass.set_pipeline(&self.pipeline);
        for group in &self.groups {
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..3, 0..1);
        }
        drop(pass);
        ctx.record_draw_calls(self.groups.len() + writers);
        self.groups.clear();
        Ok(())
    }
}

pub(in super::super) fn stencil_state(write: bool) -> wgpu::DepthStencilState {
    let face = if write {
        wgpu::StencilFaceState {
            pass_op: wgpu::StencilOperation::Zero,
            ..Default::default()
        }
    } else {
        wgpu::StencilFaceState {
            compare: wgpu::CompareFunction::Equal,
            ..Default::default()
        }
    };
    wgpu::DepthStencilState {
        format: STENCIL_FORMAT,
        depth_write_enabled: None,
        depth_compare: None,
        stencil: wgpu::StencilState {
            front: face,
            back: face,
            read_mask: 1,
            write_mask: u32::from(write),
        },
        bias: Default::default(),
    }
}

fn create_pipeline(
    device: &wgpu::Device,
    cache: Option<&wgpu::PipelineCache>,
    shader: &wgpu::ShaderModule,
    bindings: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
    mode: CompositeBlend,
) -> wgpu::RenderPipeline {
    use wgpu::{BlendComponent, BlendFactor, BlendOperation, ColorWrites};

    // Multiply needs both premultiplied colors and both coverages. Keep the original
    // backdrop alpha for the second blend, then write the source-over alpha once.
    let (src_factor, dst_factor, write_mask) = match mode {
        CompositeBlend::Normal => (
            BlendFactor::One,
            BlendFactor::OneMinusSrcAlpha,
            ColorWrites::ALL,
        ),
        CompositeBlend::Additive => (BlendFactor::One, BlendFactor::One, ColorWrites::ALL),
        CompositeBlend::MultiplyBackdrop => (
            BlendFactor::Dst,
            BlendFactor::OneMinusSrcAlpha,
            ColorWrites::COLOR,
        ),
        CompositeBlend::MultiplySource => (
            BlendFactor::OneMinusDstAlpha,
            BlendFactor::One,
            ColorWrites::ALL,
        ),
    };
    let blend = wgpu::BlendState {
        color: BlendComponent {
            src_factor,
            dst_factor,
            operation: BlendOperation::Add,
        },
        alpha: BlendComponent::OVER,
    };
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("nara.2d.canvas"),
        bind_group_layouts: &[Some(bindings)],
        immediate_size: 0,
    });
    nara_render_core::gpu::GpuContext::create_render_pipeline(
        device,
        &wgpu::RenderPipelineDescriptor {
            label: Some("nara.2d.canvas"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(blend),
                    write_mask,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache,
        },
    )
}

pub(super) fn composite_entries() -> [wgpu::BindGroupLayoutEntry; 2] {
    [
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<CompositeUniform>() as u64),
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
    ]
}
