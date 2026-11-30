use std::collections::HashMap;
use std::ops::Range;

use nara_ecs::World;
use nara_render_core::{
    CapturedRenderTime, Color, ExtractedView, RenderFramePacket, ViewDimension, ViewLoadOp,
    ViewportRect,
    gpu::{
        GraphPass, PooledTextureDescriptor, RenderPassContext, RenderPassRegistry,
        RenderTargetView, RenderViewPass, ViewGraph, WgpuRenderError, begin_color_pass,
        premultiplied_clear_color,
    },
    graph::PassId,
};

use crate::{
    gpu::LightPass2d,
    lighting::{LightingSnapshot2d, capture_lighting_2d},
    sprite_render::batching::{SpriteBatch, SpriteBatches},
};

use geometry::{FrameGeometry, TileBuffers};
use pipeline::{Pipeline, Pipelines, Projection, UniformBindings};
use textures::SpriteTextureCache;
use view_uniform::{VIEW_UNIFORM_BYTES, WgpuTileView, WgpuViewUniform};

mod geometry;
mod pipeline;
mod textures;
mod view_uniform;

pub(crate) const TILE_VIEW_BYTES: u32 = std::mem::size_of::<WgpuTileView>() as u32;

const SPRITES: u8 = 0;
const SPRITE_LAYER: u8 = 1;
const LIGHTING: u8 = 2;

/// Draws the packet's ordered 2D views into a scene attachment.
#[derive(Default)]
pub struct SpriteTilePass {
    native: Option<NativeScene>,
    lighting: LightPass2d,
    frame: u64,
    sprites: SpriteBatches,
    lights: Option<LightingSnapshot2d>,
    has_draws: Vec<bool>,
    prepared: Option<Vec<PreparedView>>,
}

impl SpriteTilePass {
    /// Installs the 2D view renderer and its lighting stage in the host registry.
    pub fn register(registry: &mut RenderPassRegistry) -> Result<(), WgpuRenderError> {
        registry.register_view_pass(ViewDimension::TwoD, Self::default())
    }

    fn clear_capture(&mut self) {
        self.prepared = None;
        self.sprites = SpriteBatches::default();
        self.lights = None;
        self.has_draws.clear();
    }

    fn prepare_draws(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
    ) -> Result<Vec<PreparedView>, WgpuRenderError> {
        let packet = ctx.frame;
        let views = packet.views();
        let batches = self
            .sprites
            .as_slice()
            .iter()
            .filter_map(|batch| Some((packet.local_view_index(batch.view_index)?, batch)));
        let mut geometry = FrameGeometry::collect(views, batches)?;
        if geometry.views.iter().all(|view| view.batches.is_empty()) {
            return Ok((0..views.len()).map(|_| PreparedView::default()).collect());
        }
        if self
            .native
            .as_ref()
            .is_some_and(|native| &native.device != ctx.device)
        {
            self.native = None;
        }
        let native = self
            .native
            .get_or_insert_with(|| NativeScene::new(ctx.device));
        let submission = self.frame;
        if native.frame != submission {
            native.frame = submission;
            native.textures.prune(ctx);
            native.uniforms.prune(submission);
        }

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

        let mut prepared = Vec::with_capacity(views.len());
        for (view, geometry) in views.iter().zip(geometry.views) {
            let Some(mapping) = view.mapping_2d() else {
                prepared.push(PreparedView::default());
                continue;
            };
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
            prepared.push(PreparedView {
                draws,
                view_binding,
                immediates,
            });
        }
        Ok(prepared)
    }
}

impl RenderViewPass for SpriteTilePass {
    fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.lighting.begin_frame();
        self.clear_capture();
        if let Some(native) = &mut self.native {
            native.tiles.prune(self.frame);
        }
    }

    fn abort_frame(&mut self) {
        self.clear_capture();
        self.lighting.abort_frame();
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.sprites = world
            .get_resource::<SpriteBatches>()
            .cloned()
            .unwrap_or_default();
        self.lights = capture_lighting_2d(world);
        self.has_draws.clear();
        self.has_draws.resize(frame.views().len(), false);
        if self.lights.is_some() {
            for batch in self.sprites.as_slice() {
                if !batch.instances.is_empty()
                    && let Some(view) = frame.local_view_index(batch.view_index)
                {
                    self.has_draws[view] = true;
                }
            }
        }
        self.prepared = None;
    }

    fn needs_hdr(&self) -> bool {
        self.lights.is_some()
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        let previous = graph.scene_color();
        let color = graph.next_version(previous);
        let load = matches!(view.load, ViewLoadOp::Load);
        if self.has_draws[graph.view_index()] {
            let layer = graph.transient(
                "2d.light_layer",
                PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    ..PooledTextureDescriptor::target(
                        graph.extent(),
                        wgpu::TextureFormat::Rgba16Float,
                    )
                },
            );
            graph.add_pass(PassId("nara.2d.sprites"), SPRITE_LAYER, &[], &[layer]);
            graph.add_pass(
                PassId("nara.2d.lighting"),
                LIGHTING,
                &[layer, previous][..1 + usize::from(load)],
                &[color],
            );
        } else {
            let previous = load.then_some(previous);
            graph.add_pass(
                PassId("nara.2d.sprites"),
                SPRITES,
                previous.as_slice(),
                &[color],
            );
        }
        graph.set_scene_color(color);
        Ok(())
    }

    fn record(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: u8,
        pass: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if step == LIGHTING {
            let lighting = self.lights.as_ref().ok_or(WgpuRenderError::InvalidTarget(
                "2D lighting was not captured",
            ))?;
            return self
                .lighting
                .execute(ctx, view, pass.read(0)?.target, lighting);
        }
        if !matches!(step, SPRITES | SPRITE_LAYER) {
            return Err(WgpuRenderError::InvalidTarget(
                "unknown 2D render graph step",
            ));
        }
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
        let index = ctx
            .frame
            .views()
            .iter()
            .position(|candidate| candidate.id == view.id)
            .ok_or(WgpuRenderError::InvalidTarget(
                "2D view does not belong to this frame",
            ))?;
        if self.prepared.is_none() {
            self.prepared = Some(self.prepare_draws(ctx)?);
        }
        let view_draws = self
            .prepared
            .as_ref()
            .and_then(|views| views.get(index))
            .ok_or(WgpuRenderError::InvalidTarget("2D view was not prepared"))?;
        let view = if step == SPRITE_LAYER {
            ExtractedView {
                load: ViewLoadOp::Clear(Color::TRANSPARENT),
                ..*view
            }
        } else {
            *view
        };
        draw_view(ctx.encoder, pass.write(0)?.target, &view, view_draws);
        ctx.record_draw_calls(view_draws.draws.len());
        ctx.record_world_instances(
            view_draws
                .draws
                .iter()
                .map(|draw| draw.instances.len())
                .sum(),
        );
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.prepared = None;
        self.native = None;
        self.lighting.clear_caches();
    }
}

#[derive(Default)]
struct PreparedView {
    draws: Vec<Draw>,
    view_binding: Option<wgpu::BindGroup>,
    immediates: Option<WgpuTileView>,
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
    encoder: &mut wgpu::CommandEncoder,
    target: RenderTargetView<'_>,
    view: &ExtractedView,
    prepared: &PreparedView,
) {
    let draws = &prepared.draws;
    if draws.is_empty() && view.load == ViewLoadOp::Load {
        return;
    }
    let mut load = view.load;
    let mut remaining = draws.as_slice();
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
            view.viewport,
            load,
            prepared.view_binding.as_ref(),
            prepared.immediates.as_ref(),
            run,
        );
        if next.is_empty() {
            break;
        }
        load = ViewLoadOp::Load;
        remaining = next;
    }
}

fn draw_run(
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    viewport: ViewportRect,
    load: ViewLoadOp,
    view_uniform: Option<&wgpu::BindGroup>,
    immediates: Option<&WgpuTileView>,
    draws: &[Draw],
) {
    let mut pass = begin_color_pass(
        encoder,
        target,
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
