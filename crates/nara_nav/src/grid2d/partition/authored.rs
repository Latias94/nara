use super::{NavChunkCoord2d, PartitionedGridNav2d, PartitionedGridNavError};
use crate::grid2d::{GridCell, GridNav2d, PADDING, TileGridProjectionExt};
use glam::Vec2;
use hodox_grid::verim::DVec2;
use nara_asset::{TileGridProjection2d, tilemap::TileRect};

impl PartitionedGridNav2d {
    /// Mount an inclusive authored storage rectangle at the given tilemap origin.
    /// Convert tile indices with [TileGridProjectionExt::storage_to_logical].
    /// Unused cells in covering pages start blocked and opaque. Hexes must be regular.
    pub fn from_tile_projection(
        rect: TileRect,
        tile_size: Vec2,
        origin: Vec2,
        tiles: TileGridProjection2d,
        diagonal: bool,
    ) -> Result<Self, PartitionedGridNavError> {
        use PartitionedGridNavError as Error;
        let (min, max) = tiles
            .dirty_rect_to_logical_bounds(rect)
            .ok_or(Error::InvalidTileRect)?;
        let projection = tiles
            .hodox_projection(tile_size, DVec2::new(origin.x.into(), origin.y.into()))
            .ok_or(Error::InvalidGeometry)?;
        let topology = tiles.topology(diagonal);
        // Use direct pages so local and signed directories share the same terrain.
        // Bound the padded cover before entering either signed loop.
        let side = min.x.abs_diff(max.x).max(min.y.abs_diff(max.y)).min(63) + 1;
        let span = |v: i32| v.div_euclid(side as i32);
        let xs = span(min.x)..=span(max.x);
        let ys = span(min.y)..=span(max.y);
        let pages =
            |r: &core::ops::RangeInclusive<i32>| u64::from(r.start().abs_diff(*r.end())) + 1;
        let limit = GridNav2d::MAX_CELLS as u64 / u64::from(side).pow(2);
        if pages(&xs) > limit / pages(&ys) {
            return Err(Error::InvalidChunkDimensions {
                max_cells: GridNav2d::MAX_CELLS,
            });
        }
        let mut nav = Self::with_projection(side, side, topology, projection)?;
        let mut padding = Vec::new();
        for y in ys {
            for x in xs.clone() {
                let coord = NavChunkCoord2d::new(x, y);
                let mut chunk =
                    GridNav2d::with_projection(side, side, topology, nav.chunk_projection(coord))
                        .map_err(|_| Error::InvalidGeometry)?;
                padding.clear();
                for j in 0..side {
                    for i in 0..side {
                        let local = GridCell::new(i, j);
                        let inside = nav
                            .compose_global_cell(coord, local)
                            .and_then(|c| tiles.logical_to_storage(c))
                            .is_some_and(|c| rect.contains((c.x, c.y)));
                        if !inside {
                            padding.push((local, PADDING));
                        }
                    }
                }
                chunk
                    .edit_batch(&padding)
                    .map_err(|_| Error::InvalidTileRect)?;
                nav.mount_chunk(coord, chunk)?;
            }
        }
        Ok(nav)
    }
}
