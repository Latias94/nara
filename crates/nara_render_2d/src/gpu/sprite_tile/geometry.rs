use std::{
    collections::HashMap,
    mem::size_of,
    ops::Range,
    sync::{Arc, Weak},
};

use bytemuck::{Pod, Zeroable};
use nara_ecs::{Entity, bevy_ecs::entity::EntityHashSet};

use super::super::frame_cache::FrameCache;
use super::super::lighting::LightingTier;
use super::{DrawPosition, ViewLighting, canvas::CanvasViews};
use crate::lighting::{
    MAX_DIRECTIONAL_LIGHTS_2D, MAX_LIGHTS_2D, MAX_RASTER_DIRECTIONAL_LIGHTS_2D,
    MAX_RASTER_LIGHTS_2D,
};
use crate::sprite_render::batching::{
    NormalMapState, SpriteBatch, SpriteBatchKind, SpriteBatches, SpriteInstance,
};
use crate::sprite_render::surface::{CapturedSurface2d, LightingDraw2d};
use crate::sprite_render::{SpriteTileChunk, capacity::Usage};
use crate::tilemap::TileChunkCoord;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};
use nara_render_core::image::{ImageColorSpace, ImageFormat};
use nara_render_core::{ExtractedView, RenderFrameSourceGeneration};

const RETAIN_CHUNKS: usize = 1_024;
const MAX_CACHED_CHUNKS: usize = 16_384;
const CHUNK_GRACE_FRAMES: u64 = 2;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct QuadInstance {
    center: [f32; 2],
    x_axis: [f32; 2],
    y_axis: [f32; 2],
    color: [f32; 4],
    uv_min: [f32; 2],
    uv_size: [f32; 2],
}

const _: () =
    assert!(size_of::<QuadInstance>() == crate::tilemap::TileAnimationStats::INSTANCE_BYTES);

impl From<&SpriteInstance> for QuadInstance {
    fn from(sprite: &SpriteInstance) -> Self {
        let color = sprite.color;
        Self {
            center: sprite.center.to_array(),
            x_axis: sprite.x_axis.to_array(),
            y_axis: sprite.y_axis.to_array(),
            color: [color.r, color.g, color.b, color.a],
            uv_min: sprite.uv.min.to_array(),
            uv_size: sprite.uv.size.to_array(),
        }
    }
}

pub(super) fn vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRIBUTES: [wgpu::VertexAttribute; 6] = wgpu::vertex_attr_array![
        0 => Float32x2, 1 => Float32x2, 2 => Float32x2, 3 => Float32x4,
        4 => Float32x2, 5 => Float32x2
    ];
    wgpu::VertexBufferLayout {
        array_stride: size_of::<QuadInstance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &ATTRIBUTES,
    }
}

// Normal-mapped sprites use their own stream so ordinary sprites and resident tile
// chunks keep the original instance stride and upload cost.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct NormalQuadInstance {
    quad: QuadInstance,
    normal: [f32; 4],
    encoding: u32,
    normal_uv_bounds: [f32; 4],
}

impl NormalQuadInstance {
    pub(super) fn capture(instance: &SpriteInstance, encoding: u32) -> Self {
        let region = instance.normal_region();
        let min = region.min.min(region.min + region.size);
        let max = region.max();
        Self {
            quad: QuadInstance::from(instance),
            normal: instance.normal,
            encoding,
            normal_uv_bounds: [min.x, min.y, max.x, max.y],
        }
    }
}

pub(super) fn normal_encoding(map: &NormalMapState) -> u32 {
    match map {
        NormalMapState::Ready(image) if image.format() == ImageFormat::Bc5 => 1,
        NormalMapState::Ready(image) if image.color_space() == ImageColorSpace::Srgb => 2,
        _ => 0,
    }
}

pub(super) fn normal_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRIBUTES: [wgpu::VertexAttribute; 9] = wgpu::vertex_attr_array![
        0 => Float32x2, 1 => Float32x2, 2 => Float32x2, 3 => Float32x4,
        4 => Float32x2, 5 => Float32x2, 6 => Float32x4, 7 => Uint32, 8 => Float32x4
    ];
    wgpu::VertexBufferLayout {
        array_stride: size_of::<NormalQuadInstance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &ATTRIBUTES,
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct TrailInstance {
    start_center: [f32; 2],
    start_offset: [f32; 2],
    end_center: [f32; 2],
    end_offset: [f32; 2],
    start_color: [f32; 4],
    end_color: [f32; 4],
}

impl TrailInstance {
    fn capture(instance: &SpriteInstance) -> Result<Self, WgpuRenderError> {
        let end = instance.trail_end.ok_or(WgpuRenderError::InvalidTarget(
            "a trail segment requires two endpoints",
        ))?;
        let color = |color: nara_core::Color| [color.r, color.g, color.b, color.a];
        Ok(Self {
            start_center: instance.center.to_array(),
            start_offset: instance.x_axis.to_array(),
            end_center: end.center.to_array(),
            end_offset: end.offset.to_array(),
            start_color: color(instance.color),
            end_color: color(end.color),
        })
    }
}

pub(super) fn trail_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRIBUTES: [wgpu::VertexAttribute; 6] = wgpu::vertex_attr_array![
        0 => Float32x2, 1 => Float32x2, 2 => Float32x2, 3 => Float32x2,
        4 => Float32x4, 5 => Float32x4
    ];
    wgpu::VertexBufferLayout {
        array_stride: size_of::<TrailInstance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &ATTRIBUTES,
    }
}

#[derive(Default)]
pub(super) struct FrameGeometry {
    dynamic_usage: Usage,
    normal_usage: Usage,
    trail_usage: Usage,
    view_usage: Usage,
    material_usage: Usage,
    pub(super) shifted_usage: Usage,
    chunk_usage: Usage,
    lighting_usage: Usage,
    pub(super) views: Vec<ViewGeometry>,
    pub(super) material_offsets: HashMap<usize, u64>,
    pub(super) lighting_offsets: HashMap<[u32; 16], u32>,
    pub(super) shifted_views: HashMap<[u32; 2], u64>,
    pub(super) chunks: HashMap<(Entity, TileChunkCoord, usize, Option<u32>), wgpu::Buffer>,
    pub(super) dynamic: Vec<QuadInstance>,
    pub(super) normals: Vec<NormalQuadInstance>,
    pub(super) trails: Vec<TrailInstance>,
}

#[derive(Default)]
pub(super) struct ViewGeometry {
    batch_usage: Usage,
    pub(super) batches: Vec<BatchGeometry>,
    pub(super) uniform_offset: Option<u64>,
    pub(super) receiver_query: ReceiverQuery,
}

#[derive(Default)]
pub(super) struct ReceiverQuery {
    painter_z: bool,
    exclusion_owners: EntityHashSet,
}

impl ReceiverQuery {
    fn capture(&mut self, view: Option<&ViewLighting>) {
        self.painter_z = false;
        self.exclusion_owners.clear();
        let Some(view) = view.filter(|view| view.forward()) else {
            return;
        };
        let Some(snapshot) = &view.snapshot else {
            return;
        };
        let raster = view.lighting_tier() == LightingTier::Raster;
        let (locals, directionals) = if raster {
            (MAX_RASTER_LIGHTS_2D, MAX_RASTER_DIRECTIONAL_LIGHTS_2D)
        } else {
            (MAX_LIGHTS_2D, MAX_DIRECTIONAL_LIGHTS_2D)
        };
        let lights = snapshot.selected_lights(locals, directionals);
        self.painter_z = lights
            .locals
            .iter()
            .map(|light| light.metadata.influence)
            .chain(
                lights
                    .directionals
                    .iter()
                    .map(|light| light.metadata.influence),
            )
            .any(|influence| influence.z_range.is_some());
        self.exclusion_owners
            .extend(
                snapshot
                    .selected_occluders(raster)
                    .iter()
                    .filter_map(|caster| {
                        caster
                            .metadata
                            .owner
                            .filter(|_| caster.metadata.requires_owner())
                    }),
            );
    }

    pub(super) fn record(
        &self,
        surface: &CapturedSurface2d,
        owner: Option<Entity>,
        z: f32,
        unlit: bool,
    ) -> LightingDraw2d {
        let owner = owner.filter(|owner| {
            !unlit && surface.receiver.receives_shadows && self.exclusion_owners.contains(owner)
        });
        let z = if self.painter_z && !unlit { z } else { 0.0 };
        surface.draw(owner, z, unlit)
    }

    pub(super) fn sprite_record<'a>(
        &self,
        sprites: &'a SpriteBatches,
        position: DrawPosition,
        default: &'a CapturedSurface2d,
        unlit: bool,
    ) -> (LightingDraw2d, &'a CapturedSurface2d) {
        let (owner, z) = sprites.lighting_identity(position.0, position.1);
        let kind = sprites.as_slice()[position.0].kind;
        let surface = owner
            .and_then(|owner| sprites.surface_for(owner, kind))
            .unwrap_or(default);
        (self.record(surface, owner, z, unlit), surface)
    }

    fn needs_splits(&self, sprites: &SpriteBatches, unlit: bool) -> bool {
        sprites.has_any_surfaces()
            || (!unlit && (self.painter_z || !self.exclusion_owners.is_empty()))
    }
}

pub(super) struct BatchGeometry {
    // Index in the selected input stream, before canvas clipping splits a run.
    pub(super) source_index: usize,
    pub(super) position: DrawPosition,
    pub(super) instances: Range<u32>,
    pub(super) uniform_offset: Option<u64>,
    pub(super) shifted_view_offset: Option<u64>,
    pub(super) lighting_offset: Option<u32>,
}

impl FrameGeometry {
    pub(super) fn finish_target(&mut self) {
        self.dynamic_usage.observe(self.dynamic.len());
        self.normal_usage.observe(self.normals.len());
        self.trail_usage.observe(self.trails.len());
        self.material_usage.observe(self.material_offsets.len());
        self.lighting_usage.observe(self.lighting_offsets.len());
        self.chunk_usage.observe(self.chunks.len());
        self.chunks.clear();
        for view in &mut self.views {
            view.batch_usage.observe(view.batches.len());
            view.batches.clear();
        }
    }

    pub(super) fn finish_frame(&mut self) {
        self.dynamic.clear();
        self.normals.clear();
        self.trails.clear();
        self.material_offsets.clear();
        self.lighting_offsets.clear();
        self.shifted_views.clear();
        self.dynamic_usage.trim_vec(&mut self.dynamic);
        self.normal_usage.trim_vec(&mut self.normals);
        self.trail_usage.trim_vec(&mut self.trails);
        self.material_usage.trim_map(&mut self.material_offsets);
        self.lighting_usage.trim_map(&mut self.lighting_offsets);
        self.shifted_usage.trim_map(&mut self.shifted_views);
        self.chunk_usage.trim_map(&mut self.chunks);
        for view in &mut self.views {
            view.batch_usage.trim_vec(&mut view.batches);
        }
        if let Some(target) = self.view_usage.finish(self.views.capacity(), 16) {
            self.views.truncate(target);
            self.views.shrink_to(target);
        }
    }

    #[cfg(test)]
    pub(super) fn collect<'a>(
        mut staging: Self,
        views: &[ExtractedView],
        batches: impl IntoIterator<Item = (usize, DrawPosition, &'a SpriteBatch)>,
        lighting: &[ViewLighting],
        (canvas, sprites): (&CanvasViews, &SpriteBatches),
    ) -> Result<Self, WgpuRenderError> {
        Self::collect_into(&mut staging, views, batches, lighting, (canvas, sprites))?;
        Ok(staging)
    }

    pub(super) fn collect_into<'a>(
        staging: &mut Self,
        views: &[ExtractedView],
        batches: impl IntoIterator<Item = (usize, DrawPosition, &'a SpriteBatch)>,
        lighting: &[ViewLighting],
        (canvas, sprites): (&CanvasViews, &SpriteBatches),
    ) -> Result<(), WgpuRenderError> {
        staging.dynamic.clear();
        staging.normals.clear();
        staging.trails.clear();
        staging.view_usage.observe(views.len());
        if staging.views.len() < views.len() {
            staging
                .views
                .resize_with(views.len(), ViewGeometry::default);
        }
        for (index, view) in staging.views[..views.len()].iter_mut().enumerate() {
            view.batches.clear();
            view.uniform_offset = None;
            view.receiver_query.capture(lighting.get(index));
        }
        let default_surface = CapturedSurface2d::default();
        for (source_index, (view_index, position, batch)) in batches.into_iter().enumerate() {
            let trail = batch.kind == SpriteBatchKind::Trail;
            let valid = views.get(view_index).is_some_and(|view| {
                view.mapping_2d().is_some()
                    && view.target == batch.target
                    && view.order == batch.view_order
                    && batch
                        .tile_chunk
                        .as_ref()
                        .is_none_or(|chunk| !trail && chunk.view == view.id)
            });
            if !valid {
                return Err(WgpuRenderError::InvalidTarget(
                    "a sprite batch does not belong to its captured view",
                ));
            }
            if batch.instances.is_empty() {
                continue;
            }
            let view_lighting = lighting.get(view_index);
            let normal_mapped = view_lighting.is_some_and(|view| view.normal_mapped(batch));
            let view_geometry = &mut staging.views[view_index];
            let query = &view_geometry.receiver_query;
            let split = view_lighting.is_some_and(ViewLighting::forward)
                && query.needs_splits(sprites, batch.unlit);
            let ranges = canvas
                .sprite_runs(position, batch.instances.len())
                .flat_map(|range| {
                    lighting_runs(
                        range,
                        split.then_some(|index| {
                            let (record, surface) = query.sprite_record(
                                sprites,
                                DrawPosition(position.0, position.1 + index),
                                &default_surface,
                                batch.unlit,
                            );
                            (
                                record,
                                surface.specular_map.as_ref(),
                                surface.mask_map.as_ref(),
                            )
                        }),
                    )
                });
            for range in ranges {
                let instances = &batch.instances[range.clone()];
                let capacity = || WgpuRenderError::Capacity("scene instances are too large");
                let start = u32::try_from(match &batch.tile_chunk {
                    Some(chunk) => chunk.first_instance + range.start,
                    None if trail => staging.trails.len(),
                    None if normal_mapped => staging.normals.len(),
                    None => staging.dynamic.len(),
                })
                .map_err(|_| capacity())?;
                let count = u32::try_from(instances.len()).map_err(|_| capacity())?;
                let end = start.checked_add(count).ok_or_else(capacity)?;
                if let Some(chunk) = &batch.tile_chunk {
                    if end as usize > chunk.geometry.len() {
                        return Err(WgpuRenderError::InvalidTarget(
                            "a tile batch exceeds its captured chunk",
                        ));
                    }
                } else if trail {
                    staging
                        .trails
                        .try_reserve(instances.len())
                        .map_err(|_| capacity())?;
                    for instance in instances {
                        staging.trails.push(TrailInstance::capture(instance)?);
                    }
                } else if normal_mapped {
                    staging
                        .normals
                        .try_reserve(instances.len())
                        .map_err(|_| capacity())?;
                    let encoding = normal_encoding(&batch.normal_map);
                    staging.normals.extend(
                        instances
                            .iter()
                            .map(|instance| NormalQuadInstance::capture(instance, encoding)),
                    );
                } else {
                    staging
                        .dynamic
                        .try_reserve(instances.len())
                        .map_err(|_| capacity())?;
                    staging
                        .dynamic
                        .extend(instances.iter().map(QuadInstance::from));
                }
                view_geometry.batches.push(BatchGeometry {
                    source_index,
                    position: DrawPosition(position.0, position.1 + range.start),
                    instances: start..end,
                    uniform_offset: None,
                    shifted_view_offset: None,
                    lighting_offset: None,
                });
            }
        }
        Ok(())
    }
}

fn lighting_runs<K: PartialEq>(
    mut range: Range<usize>,
    key: Option<impl Fn(usize) -> K>,
) -> impl Iterator<Item = Range<usize>> {
    std::iter::from_fn(move || {
        if range.is_empty() {
            return None;
        }
        let start = range.start;
        let end = if let Some(key) = &key {
            let first = key(start);
            (start + 1..range.end)
                .find(|&index| key(index) != first)
                .unwrap_or(range.end)
        } else {
            range.end
        };
        range.start = end;
        Some(start..end)
    })
}

#[derive(Default)]
pub(super) struct TileBuffers {
    resident: FrameCache<TileBufferKey, TileBuffer, RETAIN_CHUNKS, MAX_CACHED_CHUNKS>,
    staging: Vec<QuadInstance>,
    normals: Vec<NormalQuadInstance>,
    staging_usage: Usage,
    normal_usage: Usage,
}

#[derive(PartialEq, Eq, Hash)]
struct TileBufferKey {
    source: RenderFrameSourceGeneration,
    entity: Entity,
    coord: TileChunkCoord,
    normal_encoding: Option<u32>,
}

struct TileBuffer {
    geometry: Weak<[SpriteInstance]>,
    buffer: wgpu::Buffer,
}

impl TileBuffers {
    pub(super) fn prune_hidden(&mut self, world: &nara_ecs::World) {
        use crate::tilemap::Tilemap;
        use nara_scene::spatial::InheritedVisibility;

        self.resident.retain(|key, entry, _| {
            let visible = world.get::<Tilemap>(key.entity).is_some()
                && world
                    .get::<InheritedVisibility>(key.entity)
                    .is_none_or(|visibility| visibility.get());
            // Visible revisions may reuse the existing allocation. A packet-only world has
            // no extraction cache from which to infer that an entity was edited or removed.
            visible
                || crate::sprite_render::retains_tile_geometry(
                    world,
                    key.entity,
                    key.coord,
                    &entry.geometry,
                )
                .unwrap_or(true)
        });
    }

    pub(super) fn finish_frame(&mut self) {
        self.staging.clear();
        self.staging_usage.trim_vec(&mut self.staging);
        self.normals.clear();
        self.normal_usage.trim_vec(&mut self.normals);
    }

    pub(super) fn prune(&mut self, frame: u64) {
        // Keep live culled chunks below the target. Revisions without an extraction
        // owner can be recycled during the grace period.
        if self.resident.len() >= RETAIN_CHUNKS {
            self.resident.prune(frame, CHUNK_GRACE_FRAMES);
        } else {
            self.resident.retain(|_, entry, used| {
                frame.saturating_sub(used) <= CHUNK_GRACE_FRAMES
                    || entry.geometry.strong_count() > 0
            });
        }
    }

    pub(super) fn prepare(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        source: RenderFrameSourceGeneration,
        frame: u64,
        chunk: &SpriteTileChunk,
        normal_encoding: Option<u32>,
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        let key = TileBufferKey {
            source,
            entity: chunk.entity,
            coord: chunk.change.coord,
            normal_encoding,
        };
        let mut current = self.resident.peek_mut(&key);
        if let Some((entry, used)) = current.as_deref_mut()
            && std::ptr::eq(entry.geometry.as_ptr(), Arc::as_ptr(&chunk.geometry))
        {
            *used = frame;
            return Ok(entry.buffer.clone());
        }

        let bytes = if let Some(encoding) = normal_encoding {
            self.normals.clear();
            self.normals.extend(
                chunk
                    .geometry
                    .iter()
                    .map(|instance| NormalQuadInstance::capture(instance, encoding)),
            );
            self.normal_usage.observe(self.normals.len());
            bytemuck::cast_slice(&self.normals)
        } else {
            self.staging.clear();
            self.staging
                .extend(chunk.geometry.iter().map(QuadInstance::from));
            self.staging_usage.observe(self.staging.len());
            bytemuck::cast_slice(&self.staging)
        };
        let size = bytes.len() as u64;
        let max_buffer_size = ctx.device.limits().max_buffer_size;
        if size > max_buffer_size {
            return Err(WgpuRenderError::Capacity(
                "tile chunk exceeds the device buffer limit",
            ));
        }
        // Queue writes follow earlier submissions and precede this submission's draws.
        // Two revisions of a chunk in the same submission need separate buffers.
        if let Some((entry, used)) = current.as_deref_mut()
            && *used != frame
            && entry.buffer.size() >= size
        {
            ctx.write_buffer(&entry.buffer, 0, bytes);
            entry.geometry = Arc::downgrade(&chunk.geometry);
            *used = frame;
            return Ok(entry.buffer.clone());
        }

        let cache = match current {
            Some((_, used)) => *used != frame,
            None => self.resident.has_room(frame),
        };
        let capacity = if cache {
            size.next_power_of_two().min(max_buffer_size)
        } else {
            size
        };
        let buffer = ctx.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_tile_chunk_instances"),
            size: capacity,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        ctx.write_buffer(&buffer, 0, bytes);
        if cache {
            self.resident.insert(
                key,
                TileBuffer {
                    geometry: Arc::downgrade(&chunk.geometry),
                    buffer: buffer.clone(),
                },
                frame,
            );
        }
        Ok(buffer)
    }
}
