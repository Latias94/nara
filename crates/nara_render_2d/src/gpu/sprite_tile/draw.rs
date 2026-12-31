use std::ops::Range;

use nara_render_core::{
    ExtractedView, ViewLoadOp, ViewportRect,
    gpu::{WgpuRenderError, begin_raster_pass, color_attachment, premultiplied_clear_color},
};

use crate::sprite_render::clip::Scissor;

use super::{DrawPosition, PreparedView, Projection, meshes::Indices, view_uniform::WgpuTileView};

#[derive(Clone, Copy)]
pub(super) enum DrawSource {
    Sprite(DrawPosition),
    Aux(usize),
}

#[derive(Clone)]
pub(super) enum DrawGeometry {
    Quads(wgpu::Buffer),
    MultiMesh(wgpu::Buffer),
    Dynamic {
        buffers: super::meshes::dynamic::DynamicBuffers,
        indices: Range<u32>,
    },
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

#[derive(Clone, Copy)]
pub(super) struct RasterTarget<'a> {
    pub(super) color: &'a wgpu::TextureView,
    pub(super) resolve: Option<&'a wgpu::TextureView>,
    pub(super) backend: wgpu::Backend,
}

pub(super) fn draw_list(
    encoder: &mut (impl nara_render_core::gpu::PassEncoder + ?Sized),
    target: RasterTarget<'_>,
    view: &ExtractedView,
    prepared: &PreparedView,
    draws: &[Draw],
    unlit_layer: Option<bool>,
    clip: RasterClip<'_>,
) -> Result<(), WgpuRenderError> {
    if draws.is_empty() && view.load == ViewLoadOp::Load {
        return Ok(());
    }
    let mut kinds = crate::msaa_plan::ProjectionKinds::default();
    if target.backend == wgpu::Backend::Dx12 {
        for draw in draws {
            kinds.include(draw.projection == Projection::TileImmediate);
        }
    }
    if !kinds.splits_passes(target.backend) {
        // Even an empty clear must execute the inline resolve.
        return draw_run(encoder, target, view, prepared, draws, unlit_layer, clip);
    }
    if target.resolve.is_some() {
        return Err(WgpuRenderError::InvalidTarget(
            "inline 2D resolve requires a single pass",
        ));
    }
    let mut view = *view;
    for run in draws.chunk_by(|a, b| {
        (a.projection == Projection::TileImmediate) == (b.projection == Projection::TileImmediate)
    }) {
        draw_run(encoder, target, &view, prepared, run, unlit_layer, clip)?;
        view.load = ViewLoadOp::Load;
    }
    Ok(())
}

fn draw_run(
    encoder: &mut (impl nara_render_core::gpu::PassEncoder + ?Sized),
    target: RasterTarget<'_>,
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
    let resolve = target.resolve.map(|view| (view, wgpu::StoreOp::Discard));
    let mut pass = begin_raster_pass(
        encoder,
        if clip.stencil.is_some() {
            "nara.2d.masked_sprite_tile"
        } else {
            "nara.2d.sprite_tile"
        },
        &[color_attachment(target.color, load, resolve)],
        clip.stencil
            .map(|view| wgpu::RenderPassDepthStencilAttachment {
                view,
                depth_ops: None,
                stencil_ops: None,
            }),
    );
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
            DrawGeometry::Dynamic { .. } | DrawGeometry::Indirect { .. } => None,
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
        } else {
            // Dynamic instances overwrite the quad cutoff at slot 1. Only cache
            // a cutoff across draws that actually bind the same stream.
            bound_cutoff = None;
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
            DrawGeometry::Dynamic { buffers, indices } => {
                buffers.draw(&mut pass, draw.instances.start, indices.clone())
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
