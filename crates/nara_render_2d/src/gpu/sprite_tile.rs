use std::collections::HashMap;
use std::ops::Range;

use crate::gpu::{
    GpuFrameResources, LightPass2d, RenderInput, RenderPassContext, RenderPassRegistry,
    RenderTargetView, WgpuRenderError, premultiplied_clear_color,
};
use crate::sprite_render::batching::SpriteBatch;
use crate::{CapturedRenderTime, Color, ExtractedView, ViewLoadOp, ViewportRect};

use geometry::{FrameGeometry, TileBuffers};
use pipeline::{Pipeline, Pipelines, Projection, UniformBindings};
use textures::SpriteTextureCache;
use view_uniform::{VIEW_UNIFORM_BYTES, WgpuTileView, WgpuViewUniform};

mod geometry;
mod pipeline;
mod textures;
mod view_uniform;

pub(super) const TILE_VIEW_BYTES: u32 = std::mem::size_of::<WgpuTileView>() as u32;

/// Draws the packet's ordered 2D views into a scene attachment.
#[derive(Default)]
pub struct SpriteTilePass {
    native: Option<NativeScene>,
    lighting: LightPass2d,
}

impl SpriteTilePass {
    pub(super) fn begin_frame(&mut self, device: &wgpu::Device, resources: &GpuFrameResources) {
        if self
            .native
            .as_ref()
            .is_some_and(|native| &native.device != device)
        {
            self.native = None;
        }
        if let Some(native) = &mut self.native {
            native.frame = native.frame.saturating_add(1);
            native.textures.prune(resources);
            native.tiles.prune(native.frame);
            native.uniforms.prune(native.frame);
        }
    }

    pub(super) fn execute<'a>(
        &mut self,
        ctx: &mut RenderPassContext<'a>,
        frame: &RenderInput,
        passes: &mut RenderPassRegistry,
        light_layer: Option<RenderTargetView<'a>>,
    ) -> Result<(), WgpuRenderError> {
        let packet = ctx.frame;
        let views = packet.views();
        if views.is_empty() {
            ctx.clear(frame.clear_color());
            return Ok(());
        }
        for view in views {
            let viewport = view.viewport;
            if viewport.extent().is_empty()
                || u64::from(viewport.physical_x) + u64::from(viewport.physical_width)
                    > u64::from(ctx.target.extent.width)
                || u64::from(viewport.physical_y) + u64::from(viewport.physical_height)
                    > u64::from(ctx.target.extent.height)
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "scene viewport is outside its attachment",
                ));
            }
        }

        let mut geometry = FrameGeometry::collect(views, frame.indexed_sprite_batches())?;
        if geometry.views.iter().all(|view| view.batches.is_empty()) {
            for view in views {
                if view.mapping_2d().is_some() {
                    draw_view(ctx, view, None, None, &[]);
                } else {
                    passes.execute_view(ctx, view)?;
                }
            }
            return Ok(());
        }

        let native = self
            .native
            .get_or_insert_with(|| NativeScene::new(ctx.device));
        let submission = native.frame;

        let uniform_bytes = pack_uniforms(
            &mut geometry,
            views,
            packet.captured_time(),
            native.tile_projection,
            ctx.device.limits().min_uniform_buffer_offset_alignment,
        )?;
        let uniforms = (!uniform_bytes.is_empty())
            .then(|| {
                ctx.upload_buffer(
                    "nara_scene_uniforms",
                    wgpu::BufferUsages::UNIFORM,
                    &uniform_bytes,
                )
            })
            .transpose()?;
        let dynamic = (!geometry.dynamic.is_empty())
            .then(|| {
                ctx.upload_buffer(
                    "nara_sprite_instances",
                    wgpu::BufferUsages::VERTEX,
                    bytemuck::cast_slice(&geometry.dynamic),
                )
            })
            .transpose()?;
        let mut chunks = HashMap::new();

        for (view, geometry) in views.iter().zip(geometry.views) {
            let Some(mapping) = view.mapping_2d() else {
                passes.execute_view(ctx, view)?;
                continue;
            };
            let lighting = frame
                .lighting()
                .zip(light_layer)
                .filter(|_| !geometry.batches.is_empty());
            let scene_target = ctx.target;
            if let Some((_, layer)) = lighting {
                if let ViewLoadOp::Clear(clear) = view.load {
                    ctx.clear(clear);
                }
                ctx.target = layer;
            }
            let draws = geometry
                .batches
                .into_iter()
                .map(|draw| {
                    let buffer: &wgpu::Buffer = if let Some(chunk) = &draw.batch.tile_chunk {
                        let key = (chunk.entity, chunk.change.coord, chunk.geometry.as_ptr());
                        match chunks.entry(key) {
                            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                entry.insert(native.tiles.prepare(
                                    ctx,
                                    packet.source_generation(),
                                    submission,
                                    chunk,
                                )?)
                            }
                        }
                    } else {
                        dynamic.as_ref().ok_or(WgpuRenderError::Capacity(
                            "scene instance buffer is missing",
                        ))?
                    };
                    native.prepare_draw(
                        ctx,
                        draw.batch,
                        buffer,
                        draw.instances,
                        uniforms.as_ref().zip(draw.uniform_offset),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            let view_binding = uniforms
                .as_ref()
                .zip(geometry.uniform_offset)
                .map(|(buffer, offset)| {
                    let layout = native.pipelines.view_layout.as_ref().ok_or_else(|| {
                        WgpuRenderError::Validation("the 2D view layout is missing".into())
                    })?;
                    Ok::<_, WgpuRenderError>(native.uniforms.bind(
                        ctx.device,
                        layout,
                        wgpu::BufferBinding {
                            buffer,
                            offset,
                            size: wgpu::BufferSize::new(VIEW_UNIFORM_BYTES),
                        },
                        Vec::new(),
                        submission,
                    ))
                })
                .transpose()?;
            let immediates = (native.tile_projection == Projection::TileImmediate)
                .then(|| WgpuTileView::from(mapping));
            let mut sprite_view = *view;
            if lighting.is_some() {
                sprite_view.load = ViewLoadOp::Clear(Color::TRANSPARENT);
            }
            draw_view(
                ctx,
                &sprite_view,
                view_binding.as_ref(),
                immediates.as_ref(),
                &draws,
            );
            if let Some((lighting, layer)) = lighting {
                ctx.target = scene_target;
                self.lighting.execute(ctx, view, layer, lighting)?;
            }
        }
        Ok(())
    }
}

struct NativeScene {
    device: wgpu::Device,
    frame: u64,
    textures: SpriteTextureCache,
    pipelines: Pipelines,
    tiles: TileBuffers,
    tile_projection: Projection,
    uniforms: UniformBindings,
}

impl NativeScene {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            device: device.clone(),
            frame: 0,
            textures: SpriteTextureCache::new(device),
            pipelines: Pipelines::default(),
            tiles: TileBuffers::default(),
            tile_projection: Projection::for_tiles(device),
            uniforms: UniformBindings::default(),
        }
    }

    fn prepare_draw(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        batch: &SpriteBatch,
        buffer: &wgpu::Buffer,
        instances: Range<u32>,
        uniform: Option<(&wgpu::Buffer, u64)>,
    ) -> Result<Draw, WgpuRenderError> {
        let material = batch.material_extension.as_deref();
        let projection = self.tile_projection.for_batch(batch);
        let Pipeline {
            native,
            material_layout,
        } = self.pipelines.get(
            ctx.device,
            &self.textures.layout,
            ctx.target.format,
            batch,
            projection,
            self.frame,
        )?;
        let texture = self
            .textures
            .bind(ctx, batch.image.as_ref(), batch.material.sampler)?;
        let material = match (material, material_layout, uniform) {
            (Some(material), Some(layout), Some((buffer, offset))) => {
                let views = material
                    .textures
                    .iter()
                    .map(|(binding, image)| {
                        SpriteTextureCache::view(ctx, image).map(|view| (*binding, view))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let size = material.binding.uniform_bytes().len() as u64;
                Some(self.uniforms.bind(
                    ctx.device,
                    &layout,
                    wgpu::BufferBinding {
                        buffer,
                        offset,
                        size: wgpu::BufferSize::new(size),
                    },
                    views,
                    self.frame,
                ))
            }
            (None, None, None) => None,
            _ => {
                return Err(WgpuRenderError::Validation(
                    "incomplete 2D material bindings".into(),
                ));
            }
        };
        Ok(Draw {
            pipeline: native,
            projection,
            buffer: buffer.clone(),
            instances,
            texture,
            material,
        })
    }
}

fn pack_uniforms(
    geometry: &mut FrameGeometry<'_>,
    views: &[ExtractedView],
    time: Option<CapturedRenderTime>,
    tile_projection: Projection,
    alignment: u32,
) -> Result<Vec<u8>, WgpuRenderError> {
    let alignment = alignment.max(4) as usize;
    let mut bytes = Vec::new();
    let mut material_offsets = HashMap::new();
    for (geometry, view) in geometry.views.iter_mut().zip(views) {
        for draw in &mut geometry.batches {
            let material = draw.batch.material_extension.as_ref();
            let projection = tile_projection.for_batch(draw.batch);
            if geometry.uniform_offset.is_none()
                && projection.needs_view_uniform(material.is_some())
            {
                let uniform = WgpuViewUniform::capture(view, time).ok_or(
                    WgpuRenderError::InvalidTarget("a scene batch requires a 2D view"),
                )?;
                geometry.uniform_offset = Some(append_uniform(
                    &mut bytes,
                    alignment,
                    bytemuck::bytes_of(&uniform),
                )?);
            }
            let Some(material) = material else {
                continue;
            };
            let offset = match material_offsets.entry(std::sync::Arc::as_ptr(material)) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    pipeline::validate_capture(material)?;
                    *entry.insert(append_uniform(
                        &mut bytes,
                        alignment,
                        material.binding.uniform_bytes(),
                    )?)
                }
            };
            draw.uniform_offset = Some(offset);
        }
    }
    Ok(bytes)
}

fn append_uniform(
    bytes: &mut Vec<u8>,
    alignment: usize,
    data: &[u8],
) -> Result<u64, WgpuRenderError> {
    let offset = bytes
        .len()
        .checked_next_multiple_of(alignment)
        .ok_or(WgpuRenderError::Capacity("scene uniforms are too large"))?;
    let end = offset
        .checked_add(data.len())
        .ok_or(WgpuRenderError::Capacity("scene uniforms are too large"))?;
    bytes
        .try_reserve(end - bytes.len())
        .map_err(|_| WgpuRenderError::Capacity("scene uniforms are too large"))?;
    bytes.resize(offset, 0);
    bytes.extend_from_slice(data);
    Ok(offset as u64)
}

struct Draw {
    pipeline: wgpu::RenderPipeline,
    projection: Projection,
    buffer: wgpu::Buffer,
    instances: Range<u32>,
    texture: wgpu::BindGroup,
    material: Option<wgpu::BindGroup>,
}

fn draw_view(
    ctx: &mut RenderPassContext<'_>,
    view: &ExtractedView,
    view_uniform: Option<&wgpu::BindGroup>,
    immediates: Option<&WgpuTileView>,
    draws: &[Draw],
) {
    if draws.is_empty() && view.load == ViewLoadOp::Load {
        return;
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
        draw_run(ctx, view.viewport, load, view_uniform, immediates, run);
        if next.is_empty() {
            break;
        }
        load = ViewLoadOp::Load;
        remaining = next;
    }
}

fn draw_run(
    ctx: &mut RenderPassContext<'_>,
    viewport: ViewportRect,
    load: ViewLoadOp,
    view_uniform: Option<&wgpu::BindGroup>,
    immediates: Option<&WgpuTileView>,
    draws: &[Draw],
) {
    let mut pass = ctx.begin_color_pass(
        "nara_sprite_tile",
        match load {
            ViewLoadOp::Clear(color) => wgpu::LoadOp::Clear(premultiplied_clear_color(color)),
            ViewLoadOp::Load => wgpu::LoadOp::Load,
        },
    );
    let ViewportRect {
        physical_x,
        physical_y,
        physical_width,
        physical_height,
    } = viewport;
    pass.set_viewport(
        physical_x as f32,
        physical_y as f32,
        physical_width as f32,
        physical_height as f32,
        0.0,
        1.0,
    );
    pass.set_scissor_rect(physical_x, physical_y, physical_width, physical_height);
    let mut pipeline = None;
    for draw in draws {
        if pipeline != Some(&draw.pipeline) {
            pass.set_pipeline(&draw.pipeline);
            pipeline = Some(&draw.pipeline);
            if draw.projection == Projection::TileImmediate
                && let Some(immediates) = immediates
            {
                pass.set_immediates(0, bytemuck::bytes_of(immediates));
            }
        }
        pass.set_bind_group(0, &draw.texture, &[]);
        if let Some(material) = &draw.material {
            pass.set_bind_group(1, material, &[]);
        }
        if draw.projection.needs_view_uniform(draw.material.is_some())
            && let Some(view) = view_uniform
        {
            pass.set_bind_group(2, view, &[]);
        }
        pass.set_vertex_buffer(0, draw.buffer.slice(..));
        pass.draw(0..6, draw.instances.clone());
    }
}

#[cfg(test)]
mod tests;
