use std::collections::HashMap;
use std::ops::Range;

use nara_asset::Handle;
use nara_core::Vec2;
use nara_ecs::World;
use nara_render_core::{
    CapturedRenderTime, Color, ExtractedView, RenderFramePacket, RenderImage2d,
    RenderPresentationStamp, RenderTarget, ViewDimension, ViewLoadOp, ViewportRect,
    gpu::{
        GraphPass, PooledTextureDescriptor, RenderPassContext, RenderPassRegistry,
        RenderPresentationHook, RenderTargetView, RenderViewPass, ViewGraph, WgpuRenderError,
        begin_color_pass, premultiplied_clear_color,
    },
    graph::PassId,
};
use nara_window::WindowId;

use crate::{
    gpu::LightPass2d,
    lighting::{LightingSnapshot2d, LightingSources},
    sprite_render::batching::{SpriteBatch, SpriteBatchKind, SpriteBatches},
    sprite_render::presentation::{PresentedSpritePicks2d, PresentedTarget2d},
};

use super::lighting::SOURCE_FORMAT;
use geometry::{FrameGeometry, TileBuffers};
use pipeline::{DrawTarget, Pipeline, Pipelines, Projection, UniformBindings};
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
const UNLIT_LAYER: u8 = 3;

/// Draws the packet's ordered 2D views into a scene attachment.
#[derive(Default)]
pub struct SpriteTilePass {
    native: Option<NativeScene>,
    lighting: LightPass2d,
    frame: u64,
    sprites: SpriteBatches,
    view_lighting: Vec<ViewLighting>,
    prepared: Option<Vec<PreparedView>>,
    capture_picks: bool,
    recorded_picks: HashMap<(RenderTarget, RenderPresentationStamp), PresentedTarget2d>,
    pending_picks: HashMap<(RenderTarget, RenderPresentationStamp), PresentedTarget2d>,
}

impl SpriteTilePass {
    /// Installs the 2D view renderer and its lighting stage in the host registry.
    pub fn register(registry: &mut RenderPassRegistry) -> Result<(), WgpuRenderError> {
        registry.register_view_pass(ViewDimension::TwoD, Self::default())
    }

    fn clear_capture(&mut self) {
        self.prepared = None;
        self.sprites = SpriteBatches::default();
        self.view_lighting.clear();
        self.recorded_picks.clear();
    }

    fn publish_picks(world: &World, frame: &RenderFramePacket, capture: Option<PresentedTarget2d>) {
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.publish(frame, capture);
        }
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
        let submission = self.frame;
        let native = self
            .native
            .get_or_insert_with(|| NativeScene::new(ctx.device, submission));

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
        let trails = (!geometry.trails.is_empty())
            .then(|| {
                ctx.upload_buffer(
                    "nara_trail_instances",
                    wgpu::BufferUsages::VERTEX,
                    bytemuck::cast_slice(&geometry.trails),
                )
            })
            .transpose()?;
        let mut chunks = HashMap::new();

        let mut prepared = Vec::with_capacity(views.len());
        for ((view, geometry), lighting) in
            views.iter().zip(geometry.views).zip(&self.view_lighting)
        {
            let Some(mapping) = view.mapping_2d() else {
                prepared.push(PreparedView::default());
                continue;
            };
            let format = if lighting.snapshot.is_some() {
                SOURCE_FORMAT
            } else {
                ctx.target.format
            };
            let mixed = lighting.is_mixed();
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
                        let buffer = if draw.batch.kind == SpriteBatchKind::Trail {
                            &trails
                        } else {
                            &dynamic
                        };
                        buffer.as_ref().ok_or(WgpuRenderError::Capacity(
                            "scene instance buffer is missing",
                        ))?
                    };
                    let mut prepared = native.prepare_draw(
                        ctx,
                        draw.batch,
                        buffer,
                        draw.instances,
                        uniforms.as_ref().zip(draw.uniform_offset),
                        (format, mixed),
                    )?;
                    prepared.view_binding = uniforms
                        .as_ref()
                        .zip(draw.shifted_view_offset)
                        .map(|(buffer, offset)| native.bind_view(ctx, buffer, offset))
                        .transpose()?;
                    if prepared.projection == Projection::TileImmediate
                        && let Some(chunk) = &draw.batch.tile_chunk
                        && chunk.world_translation != Vec2::ZERO
                    {
                        prepared.immediates = Some(WgpuTileView::projecting_translation(
                            mapping,
                            chunk.world_translation,
                        ));
                    }
                    Ok(prepared)
                })
                .collect::<Result<Vec<_>, WgpuRenderError>>()?;
            let view_binding = uniforms
                .as_ref()
                .zip(geometry.uniform_offset)
                .map(|(buffer, offset)| native.bind_view(ctx, buffer, offset))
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
            native.frame = self.frame;
            native.tiles.prune(self.frame);
            native.textures.prune(self.frame);
            native.uniforms.prune(self.frame);
        }
    }

    fn abort_frame(&mut self) {
        self.clear_capture();
        self.lighting.abort_frame();
    }

    fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.capture_picks = world.contains_resource::<PresentedSpritePicks2d>();
        self.sprites = world
            .get_resource::<SpriteBatches>()
            .map_or_else(SpriteBatches::default, |batches| {
                batches.for_packet(world, frame)
            });
        self.view_lighting.clear();
        self.view_lighting
            .resize_with(frame.views().len(), ViewLighting::default);
        for batch in self.sprites.as_slice() {
            if !batch.instances.is_empty()
                && let Some(view) = frame.local_view_index(batch.view_index)
            {
                let lighting = &mut self.view_lighting[view];
                lighting.has_lit |= !batch.unlit;
                lighting.has_unlit |= batch.unlit;
            }
        }
        if self.view_lighting.iter().any(|lighting| lighting.has_lit) {
            let sources = LightingSources::capture(world);
            for (view, lighting) in frame.views().iter().zip(&mut self.view_lighting) {
                if lighting.has_lit {
                    lighting.snapshot = sources.for_view(world, view);
                }
            }
        }
        self.prepared = None;
    }

    fn needs_hdr(&self) -> bool {
        self.view_lighting
            .iter()
            .any(|lighting| lighting.snapshot.is_some())
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        let previous = graph.scene_color();
        let color = graph.next_version(previous);
        let load = matches!(view.load, ViewLoadOp::Load);
        let lighting = &self.view_lighting[graph.view_index()];
        if lighting.snapshot.is_some() {
            let descriptor = PooledTextureDescriptor {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                ..PooledTextureDescriptor::target(graph.extent(), SOURCE_FORMAT)
            };
            let layer = graph.transient("2d.light_layer", descriptor);
            graph.add_pass(PassId("nara.2d.sprites"), SPRITE_LAYER, &[], &[layer]);
            let mut reads = vec![layer];
            if lighting.is_mixed() {
                let unlit = graph.transient("2d.unlit_layer", descriptor);
                graph.add_pass(PassId("nara.2d.unlit"), UNLIT_LAYER, &[], &[unlit]);
                reads.push(unlit);
            }
            if load {
                reads.push(previous);
            }
            graph.add_pass(PassId("nara.2d.lighting"), LIGHTING, &reads, &[color]);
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
        let index = ctx
            .frame
            .views()
            .iter()
            .position(|candidate| candidate.id == view.id)
            .ok_or(WgpuRenderError::InvalidTarget(
                "2D view does not belong to this frame",
            ))?;
        if step == LIGHTING {
            let lighting = &self.view_lighting[index];
            let snapshot = lighting
                .snapshot
                .as_ref()
                .ok_or(WgpuRenderError::InvalidTarget(
                    "2D lighting was not captured",
                ))?;
            let unlit = lighting
                .is_mixed()
                .then(|| pass.read(1).map(|read| read.target))
                .transpose()?;
            return self
                .lighting
                .execute_layers(ctx, view, pass.read(0)?.target, unlit, snapshot);
        }
        let unlit_layer = match step {
            SPRITES => None,
            SPRITE_LAYER => Some(false),
            UNLIT_LAYER => Some(true),
            _ => {
                return Err(WgpuRenderError::InvalidTarget(
                    "unknown 2D render graph step",
                ));
            }
        };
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
        if self.prepared.is_none() {
            self.prepared = Some(self.prepare_draws(ctx)?);
        }
        let view_draws = self
            .prepared
            .as_ref()
            .and_then(|views| views.get(index))
            .ok_or(WgpuRenderError::InvalidTarget("2D view was not prepared"))?;
        let view = if unlit_layer.is_some() {
            ExtractedView {
                load: ViewLoadOp::Clear(Color::TRANSPARENT),
                ..*view
            }
        } else {
            *view
        };
        draw_view(
            ctx.encoder,
            pass.write(0)?.target,
            &view,
            view_draws,
            unlit_layer,
        );
        ctx.record_draw_calls(view_draws.draws.len());
        ctx.record_world_instances(
            view_draws
                .draws
                .iter()
                .map(|draw| draw.instances.len())
                .sum(),
        );
        if self.capture_picks {
            self.recorded_picks
                .entry(pick_key(ctx.frame))
                .or_insert_with(|| PresentedTarget2d::capture(ctx.frame, &self.sprites.picks));
        }
        Ok(())
    }

    fn presentation_hook(&mut self) -> Option<&mut dyn RenderPresentationHook> {
        Some(self)
    }

    fn clear_caches(&mut self) {
        self.clear_capture();
        self.pending_picks.clear();
        self.native = None;
        self.lighting.clear_caches();
    }
}

fn pick_key(frame: &RenderFramePacket) -> (RenderTarget, RenderPresentationStamp) {
    (frame.target().logical_id(), frame.presentation_stamp())
}

impl RenderPresentationHook for SpriteTilePass {
    fn on_window_submitted(&mut self, _world: &World, frame: &RenderFramePacket) {
        let key = pick_key(frame);
        self.lighting.finish_target(key.0);
        if let Some(picks) = self.recorded_picks.remove(&key) {
            self.pending_picks.insert(key, picks);
        }
    }

    fn on_window_discarded(&mut self, window: WindowId, stamp: RenderPresentationStamp) {
        self.pending_picks
            .remove(&(RenderTarget::Window(window), stamp));
    }

    fn on_presented(
        &mut self,
        world: &mut World,
        frame: &RenderFramePacket,
    ) -> Result<(), WgpuRenderError> {
        let picks = self.pending_picks.remove(&pick_key(frame));
        Self::publish_picks(world, frame, picks);
        Ok(())
    }

    fn on_image_submitted(&mut self, world: &World, frame: &RenderFramePacket) {
        let key = pick_key(frame);
        self.lighting.finish_target(key.0);
        let picks = self.recorded_picks.remove(&key);
        Self::publish_picks(world, frame, picks);
    }

    fn on_image_invalidated(
        &mut self,
        world: &World,
        image: Handle<RenderImage2d>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        let target = RenderTarget::Image(image);
        self.lighting.retire_target(target);
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.invalidate(target, stamp);
        }
    }

    fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        let target = RenderTarget::Window(window);
        self.lighting.retire_target(target);
        self.pending_picks
            .retain(|(pending, _), _| *pending != target);
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.invalidate(target, None);
        }
    }

    fn on_surface_detached(&mut self, world: &mut World) {
        self.clear_capture();
        self.pending_picks.clear();
        if let Some(presented) = world.get_resource::<PresentedSpritePicks2d>() {
            presented.clear();
        }
    }
}

#[derive(Default)]
struct ViewLighting {
    has_lit: bool,
    has_unlit: bool,
    snapshot: Option<LightingSnapshot2d>,
}

impl ViewLighting {
    fn is_mixed(&self) -> bool {
        self.snapshot.is_some() && self.has_unlit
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
    fn new(device: &wgpu::Device, frame: u64) -> Self {
        Self {
            device: device.clone(),
            frame,
            textures: SpriteTextureCache::new(device),
            pipelines: Pipelines::default(),
            tiles: TileBuffers::default(),
            tile_projection: Projection::for_tiles(device),
            uniforms: UniformBindings::default(),
        }
    }

    fn bind_view(
        &mut self,
        ctx: &RenderPassContext<'_>,
        buffer: &wgpu::Buffer,
        offset: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let layout =
            self.pipelines.view_layout.as_ref().ok_or_else(|| {
                WgpuRenderError::Validation("the 2D view layout is missing".into())
            })?;
        Ok(self.uniforms.bind(
            ctx.device,
            layout,
            wgpu::BufferBinding {
                buffer,
                offset,
                size: wgpu::BufferSize::new(VIEW_UNIFORM_BYTES),
            },
            Vec::new(),
            self.frame,
        ))
    }

    fn prepare_draw(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        batch: &SpriteBatch,
        buffer: &wgpu::Buffer,
        instances: Range<u32>,
        uniform: Option<(&wgpu::Buffer, u64)>,
        (format, mixed): (wgpu::TextureFormat, bool),
    ) -> Result<Draw, WgpuRenderError> {
        let material = batch.material_extension.as_deref();
        let projection = self.tile_projection.for_batch(batch);
        let Pipeline {
            native,
            material_layout,
        } = self.pipelines.get(
            ctx.device,
            &self.textures.layout,
            DrawTarget {
                format,
                coverage_only: false,
            },
            batch,
            projection,
            self.frame,
        )?;
        let coverage_pipeline = mixed
            .then(|| {
                self.pipelines
                    .get(
                        ctx.device,
                        &self.textures.layout,
                        DrawTarget {
                            format,
                            coverage_only: true,
                        },
                        batch,
                        projection,
                        self.frame,
                    )
                    .map(|pipeline| pipeline.native)
            })
            .transpose()?;
        let texture = self.textures.bind(
            ctx,
            batch.image.as_ref(),
            batch.material.sampler,
            self.frame,
        )?;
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
            coverage_pipeline,
            unlit: batch.unlit,
            projection,
            buffer: buffer.clone(),
            instances,
            texture,
            material,
            view_binding: None,
            immediates: None,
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
        let mut shifted_views = HashMap::new();
        for draw in &mut geometry.batches {
            let material = draw.batch.material_extension.as_ref();
            let projection = tile_projection.for_batch(draw.batch);
            if projection.needs_view_uniform(material.is_some()) {
                let translation = draw
                    .batch
                    .tile_chunk
                    .as_ref()
                    .map_or(Vec2::ZERO, |chunk| chunk.world_translation);
                if projection == Projection::TileUniform && translation != Vec2::ZERO {
                    let key = translation.to_array().map(f32::to_bits);
                    let offset = match shifted_views.entry(key) {
                        std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                        std::collections::hash_map::Entry::Vacant(entry) => *entry.insert(
                            append_view_uniform(&mut bytes, alignment, view, time, translation)?,
                        ),
                    };
                    draw.shifted_view_offset = Some(offset);
                } else if geometry.uniform_offset.is_none() {
                    geometry.uniform_offset = Some(append_view_uniform(
                        &mut bytes,
                        alignment,
                        view,
                        time,
                        Vec2::ZERO,
                    )?);
                }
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

fn append_view_uniform(
    bytes: &mut Vec<u8>,
    alignment: usize,
    view: &ExtractedView,
    time: Option<CapturedRenderTime>,
    world_translation: Vec2,
) -> Result<u64, WgpuRenderError> {
    let mut uniform = WgpuViewUniform::capture(view, time).ok_or(
        WgpuRenderError::InvalidTarget("a scene batch requires a 2D view"),
    )?;
    if world_translation != Vec2::ZERO
        && let Some(mapping) = view.mapping_2d()
    {
        let translation = mapping.world_to_clip(world_translation);
        uniform.world_to_clip[2][..2].copy_from_slice(&translation.to_array());
    }
    append_uniform(bytes, alignment, bytemuck::bytes_of(&uniform))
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
    coverage_pipeline: Option<wgpu::RenderPipeline>,
    unlit: bool,
    projection: Projection,
    buffer: wgpu::Buffer,
    instances: Range<u32>,
    texture: wgpu::BindGroup,
    material: Option<wgpu::BindGroup>,
    view_binding: Option<wgpu::BindGroup>,
    immediates: Option<WgpuTileView>,
}

fn draw_view(
    encoder: &mut wgpu::CommandEncoder,
    target: RenderTargetView<'_>,
    view: &ExtractedView,
    prepared: &PreparedView,
    unlit_layer: Option<bool>,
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
            prepared,
            run,
            unlit_layer,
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
    prepared: &PreparedView,
    draws: &[Draw],
    unlit_layer: Option<bool>,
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
    let mut immediates = None;
    for draw in draws {
        let selected = draw
            .coverage_pipeline
            .as_ref()
            .filter(|_| unlit_layer.is_some_and(|unlit| unlit != draw.unlit))
            .unwrap_or(&draw.pipeline);
        if pipeline != Some(selected) {
            pass.set_pipeline(selected);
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
        pass.set_bind_group(0, &draw.texture, &[]);
        if let Some(material) = &draw.material {
            pass.set_bind_group(1, material, &[]);
        }
        if draw.projection.needs_view_uniform(draw.material.is_some())
            && let Some(view) = draw
                .view_binding
                .as_ref()
                .or(prepared.view_binding.as_ref())
        {
            pass.set_bind_group(2, view, &[]);
        }
        pass.set_vertex_buffer(0, draw.buffer.slice(..));
        pass.draw(0..6, draw.instances.clone());
    }
}

#[cfg(test)]
mod tests;
