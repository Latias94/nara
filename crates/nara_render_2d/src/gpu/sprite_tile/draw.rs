use std::ops::Range;

use nara_render_core::{
    Color, ExtractedView, ViewLoadOp, ViewportRect,
    gpu::{
        RenderPassContext, RenderTargetView, WgpuRenderError, begin_color_pass,
        premultiplied_clear_color,
    },
    shader::builtin::MSAA_DEPTH,
};

use crate::sprite_render::clip::Scissor;

use super::{
    DrawPosition, NativeScene, PreparedView, Projection, meshes::Indices,
    view_uniform::WgpuTileView,
};

#[derive(Clone, Copy)]
pub(super) enum DrawSource {
    Sprite(DrawPosition),
    Aux(usize),
}

#[derive(Clone)]
pub(super) enum DrawGeometry {
    Quads(wgpu::Buffer),
    MultiMesh(wgpu::Buffer),
    Indexed {
        vertices: wgpu::Buffer,
        indices: Indices,
    },
    Indirect {
        args: wgpu::Buffer,
        binding: wgpu::BindGroup,
    },
}

#[derive(Clone)]
pub(super) struct Draw {
    pub(super) source: DrawSource,
    pub(super) pipeline: wgpu::RenderPipeline,
    pub(super) coverage_pipeline: Option<wgpu::RenderPipeline>,
    pub(super) unlit: bool,
    pub(super) projection: Projection,
    pub(super) geometry: DrawGeometry,
    pub(super) cutoff_offset: u64,
    pub(super) instances: Range<u32>,
    pub(super) texture: Option<wgpu::BindGroup>,
    pub(super) material: Option<wgpu::BindGroup>,
    pub(super) lighting: Option<DrawLighting>,
    pub(super) view_binding: Option<wgpu::BindGroup>,
    pub(super) view_uniform_offset: Option<u32>,
    pub(super) immediates: Option<WgpuTileView>,
}

#[derive(Clone)]
pub(super) struct DrawLighting {
    pub(super) maps: [crate::gpu::lighting::SurfaceMap; 3],
    pub(super) offset: u32,
    pub(super) binding: Option<wgpu::BindGroup>,
}

#[derive(Clone, Copy)]
pub(super) struct RasterClip<'a> {
    pub(super) scissor: Scissor,
    pub(super) stencil: Option<&'a wgpu::TextureView>,
}

pub(super) fn draw_list(
    encoder: &mut wgpu::CommandEncoder,
    target: RenderTargetView<'_>,
    view: &ExtractedView,
    prepared: &PreparedView,
    draws: &[Draw],
    unlit_layer: Option<bool>,
    clip: RasterClip<'_>,
) -> Result<(), WgpuRenderError> {
    if draws.is_empty() && view.load == ViewLoadOp::Load {
        return Ok(());
    }
    let mut load = view.load;
    let mut remaining = draws;
    loop {
        // The current WGPU DX12 encoder carries dirty immediate values across pipeline
        // layouts in one pass. Keep immediate and ordinary layouts in separate passes.
        let count = remaining.first().map_or(0, |first| {
            let immediate = first.projection == Projection::TileImmediate;
            remaining
                .iter()
                .take_while(|draw| (draw.projection == Projection::TileImmediate) == immediate)
                .count()
        });
        let (run, next) = remaining.split_at(count);
        draw_run(
            encoder,
            target.view,
            &ExtractedView { load, ..*view },
            prepared,
            run,
            unlit_layer,
            clip,
        )?;
        if next.is_empty() {
            return Ok(());
        }
        load = ViewLoadOp::Load;
        remaining = next;
    }
}

fn draw_run(
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    view: &ExtractedView,
    prepared: &PreparedView,
    draws: &[Draw],
    unlit_layer: Option<bool>,
    clip: RasterClip<'_>,
) -> Result<(), WgpuRenderError> {
    let load = match view.load {
        ViewLoadOp::Clear(color) => wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
        ViewLoadOp::Load | ViewLoadOp::ClearViewport(_) => wgpu::LoadOp::Load,
    };
    let mut pass = if let Some(stencil) = clip.stencil {
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("nara.2d.masked_sprite_tile"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: stencil,
                depth_ops: None,
                stencil_ops: None,
            }),
            ..Default::default()
        })
    } else {
        begin_color_pass(encoder, target, "nara.2d.sprite_tile", load)
    };
    nara_render_core::gpu::insert_render_pass_marker(&mut pass, "nara.2d.sprite_tile.draw");
    let ViewportRect {
        physical_x,
        physical_y,
        physical_width,
        physical_height,
    } = view.viewport;
    pass.set_viewport(
        physical_x as f32,
        physical_y as f32,
        physical_width as f32,
        physical_height as f32,
        0.0,
        1.0,
    );
    clip.scissor.apply(&mut pass);
    if clip.stencil.is_some() {
        pass.set_stencil_reference(1);
    }
    let mut pipeline = None;
    let mut bound_cutoff = None;
    let mut immediates = None;
    for draw in draws {
        let selected = draw
            .coverage_pipeline
            .as_ref()
            .filter(|_| unlit_layer.is_some_and(|unlit| unlit != draw.unlit))
            .unwrap_or(&draw.pipeline);
        if pipeline != Some(selected) {
            pass.set_pipeline(selected);
            // A change in lower slots can invalidate Vulkan's higher descriptor sets even
            // when the next draw uses the same lighting group. Force WGPU to bind it again.
            if draw.lighting.is_some() {
                pass.set_bind_group(3, None, &[]);
            }
            pipeline = Some(selected);
            immediates = None;
        }
        if draw.projection == Projection::TileImmediate {
            let tile_view = draw.immediates.as_ref().or(prepared.immediates.as_ref());
            if tile_view != immediates
                && let Some(tile_view) = tile_view
            {
                pass.set_immediates(0, bytemuck::bytes_of(tile_view));
                immediates = Some(tile_view);
            }
        }
        pass.set_bind_group(
            0,
            draw.texture
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget("missing 2D primary texture"))?,
            &[],
        );
        if let Some(material) = &draw.material {
            pass.set_bind_group(1, material, &[]);
        }
        if let DrawGeometry::Indirect { binding, .. } = &draw.geometry {
            pass.set_bind_group(1, binding, &[]);
        }
        if draw.projection.needs_view_uniform(draw.material.is_some())
            && let Some(view) = draw
                .view_binding
                .as_ref()
                .or(prepared.view_binding.as_ref())
        {
            pass.set_bind_group(2, view, draw.view_uniform_offset.as_slice());
        }
        if let Some(lighting) = &draw.lighting
            && let Some(binding) = &lighting.binding
        {
            pass.set_bind_group(3, binding, &[lighting.offset]);
        }
        let cutoff_slot = match draw.geometry {
            DrawGeometry::Quads(_) => Some(1),
            DrawGeometry::Indexed { .. } => Some(2),
            DrawGeometry::MultiMesh(_) => Some(3),
            DrawGeometry::Indirect { .. } => None,
        };
        if let Some(slot) = cutoff_slot {
            let offset = draw.cutoff_offset;
            if bound_cutoff != Some((slot, offset)) {
                let buffer = prepared
                    .cutoffs
                    .as_ref()
                    .ok_or(WgpuRenderError::InvalidTarget("missing 2D cutoff stream"))?;
                let bytes = prepared.cutoff_mode.span(draw.projection) as u64 * 4;
                pass.set_vertex_buffer(slot, buffer.slice(offset..offset + bytes));
                bound_cutoff = Some((slot, offset));
            }
        }
        match &draw.geometry {
            DrawGeometry::MultiMesh(buffer) => {
                super::multi_mesh::bind_instances(&mut pass, buffer);
                pass.draw(0..6, draw.instances.clone());
            }
            DrawGeometry::Quads(buffer) => {
                pass.set_vertex_buffer(0, buffer.slice(..));
                pass.draw(0..6, draw.instances.clone());
            }
            DrawGeometry::Indexed { vertices, indices } => {
                pass.set_vertex_buffer(0, vertices.slice(..));
                let (offset, instances) = prepared.cutoff_mode.mesh_instance(draw.instances.start);
                pass.set_vertex_buffer(1, indices.transforms.slice(offset..));
                pass.set_index_buffer(indices.buffer.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..indices.count, 0, instances);
            }
            DrawGeometry::Indirect { args, .. } => {
                nara_render_core::gpu::insert_render_pass_marker(
                    &mut pass,
                    "nara.2d.particles.draw",
                );
                pass.draw_indirect(args, 0);
            }
        }
    }
    Ok(())
}

impl NativeScene {
    pub(super) fn clear_viewport_color(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        target: RenderTargetView<'_>,
        viewport: ViewportRect,
        color: Color,
        preserve_outside: bool,
    ) -> Result<(), WgpuRenderError> {
        let shader = self.clear_shader.get_or_insert_with(|| {
            ctx.device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("nara_2d_viewport_clear"),
                    source: wgpu::ShaderSource::Wgsl(MSAA_DEPTH.into()),
                })
        });
        let pipeline_cache = ctx.pipeline_cache();
        let (pipeline, layout) =
            self.clear_pipelines
                .get_or_try_create(target.format, self.frame, |device| {
                    let target_state = Some(wgpu::ColorTargetState {
                        format: target.format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    });
                    let pipeline = nara_render_core::gpu::GpuContext::create_render_pipeline(
                        device,
                        &wgpu::RenderPipelineDescriptor {
                            label: Some("nara_2d_viewport_clear_color"),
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
                                targets: &[target_state],
                            }),
                            primitive: Default::default(),
                            depth_stencil: None,
                            multisample: Default::default(),
                            multiview_mask: None,
                            cache: pipeline_cache,
                        },
                    );
                    let layout = pipeline.get_bind_group_layout(0);
                    Ok((pipeline, layout))
                })?;
        let linear = premultiplied_clear_color(color);
        let rgba = [
            linear.r as f32,
            linear.g as f32,
            linear.b as f32,
            linear.a as f32,
        ];
        let (uniform, uniform_alloc) = ctx.upload_buffer_with_allocation(
            "nara_2d_viewport_clear_color",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&rgba),
        )?;
        let binding = self.clear_groups.optional(
            (layout.clone(), uniform.clone()),
            [Some(uniform_alloc)],
            || {
                nara_render_core::gpu::GpuContext::create_bind_group(
                    ctx.device,
                    &wgpu::BindGroupDescriptor {
                        label: Some("nara_2d_viewport_clear_color"),
                        layout: &layout,
                        entries: &[wgpu::BindGroupEntry {
                            binding: 2,
                            resource: uniform.as_entire_binding(),
                        }],
                    },
                )
            },
        );
        let load = if preserve_outside {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        };
        let mut pass = begin_color_pass(ctx.encoder, target.view, "nara_2d_clear_viewport", load);
        pass.set_viewport(
            viewport.physical_x as f32,
            viewport.physical_y as f32,
            viewport.physical_width as f32,
            viewport.physical_height as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(
            viewport.physical_x,
            viewport.physical_y,
            viewport.physical_width,
            viewport.physical_height,
        );
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        ctx.record_draw_calls(1);
        Ok(())
    }
}
