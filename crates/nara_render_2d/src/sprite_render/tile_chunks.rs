use std::{collections::BTreeMap, sync::Arc};

use nara_core::{Affine2, Color, Vec2};
use nara_ecs::{Entity, bevy_ecs::entity::EntityHashMap};
use nara_render_core::ViewMapping2d;
use nara_render_data::RenderLayers;

use crate::camera::parallax::ParallaxPlacement;
use crate::sprite::{SpriteMaterial, compare_world_sort_y};
use crate::tilemap::{
    DEFAULT_CHUNK_SIZE, DirtyTileChunk, TileAtlasLayout, TileChunkCoord, TileCoord,
    TileGridProjection2d, TileGridTopology, TileIndex, TileRotation, TileSet, Tilemap,
};

use super::{
    ExtractedSprite, ExtractedSpriteKind, PreparedMaterial2d, SpriteInstance, TextureUvRect,
};

const CHUNK_WIDTH: usize = DEFAULT_CHUNK_SIZE as usize;

#[derive(Debug, Default)]
pub(super) struct TileChunkCache {
    maps: EntityHashMap<CachedTilemap>,
}

impl TileChunkCache {
    pub(super) fn retain(&mut self, mut exists: impl FnMut(Entity, &Arc<()>, u64) -> bool) {
        self.maps
            .retain(|&entity, cached| exists(entity, &cached.instance, cached.cell_revision));
    }

    #[cfg(feature = "wgpu")]
    pub(super) fn retains_geometry(
        &self,
        entity: Entity,
        coord: TileChunkCoord,
        geometry: &std::sync::Weak<[SpriteInstance]>,
    ) -> bool {
        self.maps
            .get(&entity)
            .and_then(|map| map.chunks.entries.get(&coord))
            .is_some_and(|chunk| std::ptr::eq(Arc::as_ptr(&chunk.data.geometry), geometry.as_ptr()))
    }

    pub(super) fn capture(
        &mut self,
        entity: Entity,
        map: &Tilemap,
        affine: Affine2,
        tileset: Option<&TileSet>,
        has_normal_map: bool,
    ) -> Arc<TilemapChunks> {
        // Recovery can race the mutable extraction prepass. Never acknowledge
        // or cache geometry from the previous epoch while awaiting a rebuild.
        let mut state = map.mutation_log().snapshot();
        let epoch = state.epoch();
        if !map.visuals_current(epoch) {
            self.maps.remove(&entity);
            return Arc::default();
        }
        let default = SpriteMaterial::default();
        let material = tileset.map_or(&default, TileSet::material);
        let atlas = tileset
            .and_then(TileSet::atlas)
            .filter(|layout| layout.is_valid());
        let key = ChunkGeometryKey {
            planes: map
                .auto_layers()
                .map(|d| (d.id, d.topology, d.z_order_offset))
                .collect(),
            affine: affine.to_cols_array().map(crate::canonical_f32_bits),
            tile_size: map.tile_size.to_array().map(crate::canonical_f32_bits),
            projection: crate::ProjectionKey::from(map.projection),
            sprite_size: map
                .sprite_size
                .map(|size| size.to_array().map(crate::canonical_f32_bits)),
            y_sort_anchor: map
                .y_sort_anchor
                .map(|anchor| anchor.to_array().map(crate::canonical_f32_bits)),
            tint: [
                material.tint.r,
                material.tint.g,
                material.tint.b,
                material.tint.a,
            ]
            .map(crate::canonical_f32_bits),
            textured: material.texture.is_some(),
            has_normal_map,
            atlas: atlas.clone(),
        };
        let previous = self
            .maps
            .get(&entity)
            .filter(|cached| cached.epoch == epoch);
        let same_geometry = previous.is_some_and(|cached| {
            Arc::ptr_eq(&cached.instance, map.instance()) && cached.key == key
        });
        if let Some(cached) = previous
            && same_geometry
            && cached.cell_revision == map.cell_revision()
        {
            if state
                .pending(crate::tilemap::TilemapConsumer::Render)
                .is_some()
            {
                state.commit(crate::tilemap::TilemapConsumer::Render, 0);
            }
            return Arc::clone(&cached.chunks);
        }

        // Recheck before publishing so expensive tessellation need not hold the log lock.
        drop(state);
        let mut scanned = 0;
        let entries = map
            .chunk_revisions()
            .map(|change| {
                let prior = previous.and_then(|cached| cached.chunks.entries.get(&change.coord));
                let data = match prior {
                    Some(prior) if same_geometry && prior.data.change == change => {
                        Arc::clone(&prior.data)
                    }
                    prior => {
                        let data = TileChunkGeometry::build(
                            change,
                            map,
                            affine,
                            material,
                            atlas.as_ref(),
                            has_normal_map,
                            prior.map(|entry| &entry.data.geometry),
                        );
                        scanned += data.cells.len() + data.invalid_tile_regions;
                        Arc::new(data)
                    }
                };
                (
                    change.coord,
                    TileChunk {
                        data,
                        column_starts: BTreeMap::new(),
                    },
                )
            })
            .collect();
        let mut chunks = TilemapChunks {
            entries,
            ..TilemapChunks::default()
        };
        chunks.reindex();
        let mut state = map.mutation_log().snapshot();
        if state.epoch() != epoch {
            self.maps.remove(&entity);
            return Arc::default();
        }
        state.commit(crate::tilemap::TilemapConsumer::Render, scanned);
        let chunks = Arc::new(chunks);
        self.maps.insert(
            entity,
            CachedTilemap {
                epoch,
                instance: Arc::clone(map.instance()),
                cell_revision: map.cell_revision(),
                key,
                chunks: Arc::clone(&chunks),
            },
        );
        chunks
    }
}

#[derive(Debug)]
struct CachedTilemap {
    epoch: u64,
    instance: Arc<()>,
    cell_revision: u64,
    key: ChunkGeometryKey,
    chunks: Arc<TilemapChunks>,
}

#[derive(Debug, PartialEq)]
struct ChunkGeometryKey {
    planes: Vec<(u16, TileGridTopology, i32)>,
    affine: [u32; 6],
    tile_size: [u32; 2],
    projection: crate::ProjectionKey,
    sprite_size: Option<[u32; 2]>,
    y_sort_anchor: Option<[u32; 2]>,
    tint: [u32; 4],
    textured: bool,
    has_normal_map: bool,
    atlas: Option<TileAtlasLayout>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct TilemapChunks {
    pub(super) entries: BTreeMap<TileChunkCoord, TileChunk>,
    pub(super) cell_count: usize,
    pub(super) invalid_tile_regions: usize,
    pub(super) invalid_texture_regions: usize,
}

impl TilemapChunks {
    fn reindex(&mut self) {
        // Authored cells are ordered by (x, y), so cells in different chunk rows interleave
        // by column. Prefix sums recover the same tie-breaker without visiting every cell.
        let mut columns = BTreeMap::<(usize, i32), [usize; CHUNK_WIDTH]>::new();
        self.cell_count = 0;
        self.invalid_tile_regions = 0;
        self.invalid_texture_regions = 0;
        for (&coord, chunk) in &self.entries {
            self.cell_count += chunk.data.cells.len();
            self.invalid_tile_regions += chunk.data.invalid_tile_regions;
            self.invalid_texture_regions += chunk.data.invalid_texture_regions;
            for (&rank, counts) in &chunk.data.columns {
                let totals = columns.entry((rank, coord.x)).or_default();
                for (total, &count) in totals.iter_mut().zip(counts) {
                    *total += usize::from(count);
                }
            }
        }
        let mut next = 0;
        for totals in columns.values_mut() {
            for count in totals {
                let total = std::mem::replace(count, next);
                next += total;
            }
        }
        for (&coord, chunk) in &mut self.entries {
            for (&rank, counts) in &chunk.data.columns {
                let starts = columns.get_mut(&(rank, coord.x)).expect("indexed plane");
                chunk.column_starts.insert(rank, *starts);
                for (start, &count) in starts.iter_mut().zip(counts) {
                    *start += usize::from(count);
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct TileChunk {
    pub(super) data: Arc<TileChunkGeometry>,
    column_starts: BTreeMap<usize, [usize; CHUNK_WIDTH]>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct TilePlayback {
    pub(super) atlas: TileAtlasLayout,
    pub(super) animations: Arc<nara_render_data::TileAnimationTable>,
    pub(super) elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ExtractedTilemap {
    pub(super) playback: Option<TilePlayback>,
    pub(super) entity: Entity,
    pub(super) layers: RenderLayers,
    pub(super) unlit: bool,
    pub(super) first_sprite: u64,
    pub(super) material: SpriteMaterial,
    pub(super) material_extension: Option<Arc<PreparedMaterial2d>>,
    pub(super) order: crate::sprite::PainterOrder,
    pub(super) sort_offset: Option<f32>,
    pub(super) chunks: Arc<TilemapChunks>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct TileCellView {
    pub(super) animated: bool,
    pub(super) source_order: u64,
    pub(super) world_sort_y: f32,
    pub(super) sort_y_from_entity: Option<f32>,
    pub(super) center_from_entity: Vec2,
    pub(super) instance: SpriteInstance,
}

impl ExtractedTilemap {
    #[inline]
    pub(super) fn tile_view(&self, chunk: &TileChunk, index: usize) -> TileCellView {
        let cell = &chunk.data.cells[index];
        let mut instance = chunk.data.geometry[index];
        let mut animated = false;
        if let Some(playback) = &self.playback
            && let Some(clip) = playback.animations.get(&cell.tile.raw())
        {
            animated = true;
            let frame = TileIndex(clip.resolve_tile_id(playback.elapsed_ms));
            if let Some(uv) = playback.atlas.normalized_region(frame) {
                instance.uv = TextureUvRect::new(uv.min, uv.size)
                    .flipped(instance.uv.size.x < 0., instance.uv.size.y < 0.);
            }
        }
        let order = chunk.column_starts[&cell.rank][column_index(cell.coord)]
            + usize::from(cell.column_offset);
        TileCellView {
            animated,
            source_order: self.first_sprite + order as u64,
            world_sort_y: self
                .sort_offset
                .map_or(cell.world_sort_y, |_| self.order.sort_y),
            sort_y_from_entity: self.sort_offset.or(cell.sort_y_from_entity),
            center_from_entity: cell.center_from_entity,
            instance,
        }
    }

    pub(super) fn sprite(&self, chunk: &TileChunk, index: usize) -> ExtractedSprite {
        let cell = &chunk.data.cells[index];
        let view = self.tile_view(chunk, index);
        ExtractedSprite {
            entity: self.entity,
            layers: self.layers,
            unlit: self.unlit,
            source_order: view.source_order,
            kind: ExtractedSpriteKind::TilemapCell {
                coord: cell.coord,
                tile: cell.tile,
            },
            material: self.material.clone(),
            normal_map: None,
            material_extension: self.material_extension.clone(),
            texture_region: view.instance.uv,
            world_center: view.instance.center,
            world_x_axis: view.instance.x_axis,
            world_y_axis: view.instance.y_axis,
            color: view.instance.color,
            layer: self.order.layer,
            world_z: self.order.z,
            sort_key: self.order.sort_key,
            world_sort_y: view.world_sort_y,
            center_from_entity: Some(view.center_from_entity),
            parallax_anchor: None,
            sort_y_from_entity: view.sort_y_from_entity.map(|offset| (self.entity, offset)),
            pickable: false,
            trail: None,
            normal: view.instance.normal,
            slice_uv: None,
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct TileChunkGeometry {
    pub(super) change: DirtyTileChunk,
    pub(super) geometry: Arc<[SpriteInstance]>,
    cells: Vec<ChunkCell>,
    columns: BTreeMap<usize, [u8; CHUNK_WIDTH]>,
    local_bounds: ChunkBounds,
    world_bounds: ChunkBounds,
    relative_bounds: ChunkBounds,
    invalid_tile_regions: usize,
    invalid_texture_regions: usize,
    #[cfg(feature = "wgpu")]
    first_sort_y: Option<(f32, Option<f32>)>,
}

impl TileChunkGeometry {
    fn build(
        change: DirtyTileChunk,
        map: &Tilemap,
        affine: Affine2,
        material: &SpriteMaterial,
        atlas: Option<&TileAtlasLayout>,
        has_normal_map: bool,
        old_geometry: Option<&Arc<[SpriteInstance]>>,
    ) -> Self {
        let projected = map.projection != TileGridProjection2d::Orthogonal;
        let sprite_size = map.sprite_size.unwrap_or(map.tile_size);
        let [local_x, local_y] = [
            Vec2::new(sprite_size.x * 0.5, 0.0),
            Vec2::new(0.0, sprite_size.y * 0.5),
        ];
        let [world_x, world_y] = [
            affine.transform_vector2(local_x),
            affine.transform_vector2(local_y),
        ];
        let mut columns = BTreeMap::<usize, [u8; CHUNK_WIDTH]>::new();
        let mut local_bounds = ChunkBounds::EMPTY;
        let mut world_bounds = ChunkBounds::EMPTY;
        let mut relative_bounds = ChunkBounds::EMPTY;
        if projected {
            let (min, mut max) = map.projection.chunk_bounds_local(
                (change.coord.x, change.coord.y),
                DEFAULT_CHUNK_SIZE,
                map.tile_size,
                sprite_size,
            );
            if map
                .auto_layers()
                .any(|layer| layer.topology == TileGridTopology::DualGrid)
            {
                max += map.tile_size * 0.5;
            }
            local_bounds = ChunkBounds { min, max };
            relative_bounds = local_bounds.transformed(affine, Vec2::ZERO);
            world_bounds = local_bounds.transformed(affine, affine.translation);
        }
        let mut invalid_tile_regions = 0;
        let mut invalid_texture_regions = 0;
        let mut tiles = Vec::new();
        let mut cached_region = None;
        for (rank, topology, coord, cell) in map.cells_in_chunk(change.coord) {
            let uv = if material.texture.is_some() {
                let region = match cached_region {
                    Some((tile, region)) if tile == cell.tile => region,
                    _ => {
                        let region = atlas
                            .and_then(|atlas| atlas.normalized_region(cell.tile))
                            .map(|region| TextureUvRect::new(region.min, region.size));
                        cached_region = Some((cell.tile, region));
                        region
                    }
                };
                let Some(uv) = region else {
                    invalid_tile_regions += 1;
                    continue;
                };
                uv.flipped(cell.flip_x, cell.flip_y)
            } else {
                TextureUvRect::FULL.flipped(cell.flip_x, cell.flip_y)
            };
            let valid_uv = uv.is_valid();
            invalid_texture_regions += usize::from(!valid_uv);
            let local_center = map.cell_center_local(coord)
                + match topology {
                    TileGridTopology::Standard => Vec2::ZERO,
                    TileGridTopology::DualGrid => map.tile_size * 0.5,
                };
            let center_from_entity = affine.transform_vector2(local_center);
            let center = affine.transform_point2(local_center);
            let (x_axis, y_axis) = match cell.rotation {
                TileRotation::None => (world_x, world_y),
                TileRotation::Ccw90 => (world_y, -world_x),
                TileRotation::Ccw180 => (-world_x, -world_y),
                TileRotation::Ccw270 => (-world_y, world_x),
            };
            // Quarter turns permute or negate the same two basis vectors.
            if !projected {
                local_bounds.include_quad(local_center, local_x, local_y);
                world_bounds.include_quad(center, x_axis, y_axis);
                relative_bounds.include_quad(center_from_entity, x_axis, y_axis);
            }
            let anchor = map.y_sort_anchor.map(|offset| local_center + offset);
            let column_offset = &mut columns.entry(rank).or_default()[column_index(coord)];
            tiles.push((
                ChunkCell {
                    rank,
                    coord,
                    tile: cell.tile,
                    valid_uv,
                    column_offset: *column_offset,
                    world_sort_y: anchor.map_or(if projected { center.y } else { 0.0 }, |anchor| {
                        affine.transform_point2(anchor).y
                    }),
                    sort_y_from_entity: anchor
                        .map(|anchor| affine.transform_vector2(anchor).y)
                        .or(projected.then_some(center_from_entity.y)),
                    center_from_entity,
                },
                SpriteInstance {
                    center,
                    x_axis,
                    y_axis,
                    color: multiply_color(material.tint, cell.color),
                    uv,
                    normal: if has_normal_map {
                        super::surface::normal_basis(x_axis, y_axis, uv)
                    } else {
                        SpriteInstance::DEFAULT_NORMAL
                    },
                    trail_end: None,
                    slice_uv: None,
                },
            ));
            *column_offset += 1;
        }
        tiles.sort_unstable_by(|(a, _), (b, _)| {
            compare_world_sort_y(a.world_sort_y, b.world_sort_y)
                .then_with(|| (a.rank, a.coord).cmp(&(b.rank, b.coord)))
        });
        let (cells, instances): (Vec<_>, Vec<_>) = tiles.into_iter().unzip();
        #[cfg(feature = "wgpu")]
        let first_sort_y = cells.iter().find(|cell| cell.valid_uv).map(|first| {
            let relative = cells
                .iter()
                .filter(|cell| cell.valid_uv)
                .filter_map(|cell| cell.sort_y_from_entity)
                .max_by(f32::total_cmp);
            (first.world_sort_y, relative)
        });
        // A change in metadata can leave vertex bytes identical. Keep their GPU identity.
        let geometry = match old_geometry.filter(|old| {
            old.len() == instances.len()
                && old
                    .iter()
                    .zip(&instances)
                    .all(|(a, b)| a.vertex_bits() == b.vertex_bits())
        }) {
            Some(old) => Arc::clone(old),
            None => instances.into(),
        };
        Self {
            change,
            geometry,
            cells,
            columns,
            local_bounds,
            world_bounds,
            relative_bounds,
            invalid_tile_regions,
            invalid_texture_regions,
            #[cfg(feature = "wgpu")]
            first_sort_y,
        }
    }

    #[cfg(feature = "wgpu")]
    pub(super) fn first_sort_y(&self, placement: Option<ParallaxPlacement>) -> Option<f32> {
        let (world, relative) = self.first_sort_y?;
        Some(match (placement, relative) {
            (Some(pose), Some(offset)) => pose.presented.y + offset,
            _ => world,
        })
    }

    pub(super) fn drawable_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.cells
            .iter()
            .enumerate()
            .filter_map(|(index, cell)| cell.valid_uv.then_some(index))
    }

    pub(super) fn may_intersect(
        &self,
        mapping: ViewMapping2d,
        placement: Option<ParallaxPlacement>,
        retain_shifted: bool,
    ) -> bool {
        if self.geometry.is_empty() {
            return false;
        }
        if !self.local_bounds.is_finite() {
            return true;
        }
        if let Some(pose) = placement {
            // CPU projection uses entity-relative offsets. The retained GPU path applies
            // the shift in the camera uniform to authored world-space vertices.
            self.relative_bounds.may_intersect(mapping, pose.presented)
                || (retain_shifted
                    && self
                        .world_bounds
                        .may_intersect(mapping, pose.presented - pose.authored))
        } else {
            self.world_bounds.may_intersect(mapping, Vec2::ZERO)
        }
    }
}

#[derive(Debug, PartialEq)]
struct ChunkCell {
    rank: usize,
    coord: TileCoord,
    tile: TileIndex,
    valid_uv: bool,
    column_offset: u8,
    world_sort_y: f32,
    sort_y_from_entity: Option<f32>,
    center_from_entity: Vec2,
}

fn column_index(coord: TileCoord) -> usize {
    coord.x.rem_euclid(DEFAULT_CHUNK_SIZE) as usize
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ChunkBounds {
    min: Vec2,
    max: Vec2,
}

impl ChunkBounds {
    const EMPTY: Self = Self {
        min: Vec2::splat(f32::INFINITY),
        max: Vec2::splat(f32::NEG_INFINITY),
    };
    const UNBOUNDED: Self = Self {
        min: Vec2::splat(f32::NEG_INFINITY),
        max: Vec2::splat(f32::INFINITY),
    };

    fn include_quad(&mut self, center: Vec2, x_axis: Vec2, y_axis: Vec2) {
        let radius = x_axis.abs() + y_axis.abs();
        let radius = Vec2::new(radius.x.next_up(), radius.y.next_up());
        let min = center - radius;
        let max = center + radius;
        let min = Vec2::new(min.x.next_down(), min.y.next_down());
        let max = Vec2::new(max.x.next_up(), max.y.next_up());
        if !min.is_finite() || !max.is_finite() {
            *self = Self::UNBOUNDED;
        } else {
            self.min = self.min.min(min);
            self.max = self.max.max(max);
        }
    }

    // Transform both extrema per basis vector. Pad before cancellation, since
    // the GPU transforms the center and the two half-axes separately.
    fn transformed(self, affine: Affine2, translation: Vec2) -> Self {
        let x = affine.matrix2.x_axis;
        let y = affine.matrix2.y_axis;
        let extent = self.min.abs().max(self.max.abs());
        let margin =
            (x.abs() * extent.x + y.abs() * extent.y + translation.abs()) * (8.0 * f32::EPSILON);
        let (x0, x1) = (x * self.min.x, x * self.max.x);
        let (y0, y1) = (y * self.min.y, y * self.max.y);
        Self {
            min: x0.min(x1) + y0.min(y1) + translation - margin,
            max: x0.max(x1) + y0.max(y1) + translation + margin,
        }
    }

    fn is_finite(self) -> bool {
        self.min.is_finite() && self.max.is_finite()
    }

    fn may_intersect(self, mapping: ViewMapping2d, translation: Vec2) -> bool {
        if !self.is_finite() {
            return true;
        }
        let matrix = mapping.world_to_clip_matrix();
        let x = matrix.x_axis.truncate();
        let y = matrix.y_axis.truncate();
        let min_x = x * self.min.x;
        let max_x = x * self.max.x;
        let min_y = y * self.min.y;
        let max_y = y * self.max.y;
        let origin = mapping.world_to_clip(translation);
        let min = min_x.min(max_x) + min_y.min(max_y) + origin;
        let max = min_x.max(max_x) + min_y.max(max_y) + origin;
        // Cover rounding in the bounds, affine projection and per-vertex additions. Use
        // magnitudes before cancellation, including for a camera at large coordinates.
        let extent = self.min.abs().max(self.max.abs()) + translation.abs();
        let magnitude = x.abs() * extent.x + y.abs() * extent.y + matrix.z_axis.truncate().abs();
        let margin = (magnitude + Vec2::ONE) * (16.0 * f32::EPSILON);
        !min.is_finite()
            || !max.is_finite()
            || !margin.is_finite()
            || (min.cmple(Vec2::ONE + margin) & max.cmpge(-Vec2::ONE - margin)).all()
    }
}

fn multiply_color(left: Color, right: Color) -> Color {
    Color::rgba(
        left.r * right.r,
        left.g * right.g,
        left.b * right.b,
        left.a * right.a,
    )
}

#[cfg(test)]
#[path = "../../tests/unit/sprite_render/tile_chunks/tests.rs"]
mod tests;
