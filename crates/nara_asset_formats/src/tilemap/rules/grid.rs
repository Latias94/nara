use super::{lookup::translate, *};
use TileSetAssetError::InvalidTerrainGrid;

type Coord = (i32, i32);

/// Row-major visual tiles from the bottom left, in increasing X then Y.
/// Dual-grid coordinates are integer SW anchors. Add (+0.5, +0.5) tile units
/// to their positions for rendering, leaving logical collision unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAutoLayer {
    pub layer_id: u16,
    pub topology: TileGridTopology,
    pub z_order_offset: i32,
    pub origin: Coord,
    pub width: u32,
    pub height: u32,
    pub cells: Vec<Option<ResolvedRuleTile>>,
}

struct Grid<'a> {
    cells: &'a [Option<TileTerrainId>],
    width: u32,
    height: u32,
    origin: Coord,
}

impl Grid<'_> {
    fn get(&self, (x, y): Coord) -> Option<Option<TileTerrainId>> {
        let x = u32::try_from(i64::from(x) - i64::from(self.origin.0)).ok()?;
        let y = u32::try_from(i64::from(y) - i64::from(self.origin.1)).ok()?;
        if x < self.width && y < self.height {
            Some(self.cells[y as usize * self.width as usize + x as usize])
        } else {
            None
        }
    }
}

impl TileRuleLookup<'_> {
    fn grid<'a>(
        &self,
        cells: &'a [Option<TileTerrainId>],
        width: u32,
        height: u32,
        origin: Coord,
    ) -> Result<Grid<'a>, TileSetAssetError> {
        if usize::try_from(u64::from(width) * u64::from(height)).ok() != Some(cells.len())
            || (!cells.is_empty()
                && (origin.0.checked_add_unsigned(width - 1).is_none()
                    || origin.1.checked_add_unsigned(height - 1).is_none()))
        {
            return Err(InvalidTerrainGrid);
        }
        for &id in cells.iter().flatten() {
            if !self.contains_terrain(id) {
                return Err(TileSetAssetError::UnknownTerrain(id));
            }
        }
        Ok(Grid {
            cells,
            width,
            height,
            origin,
        })
    }

    /// Resolves each declared layer in declaration order against the same logical grid.
    /// An empty layer list selects standard layer zero. Outside cells are empty.
    pub fn resolve_auto_layers_grid(
        &self,
        cells: &[Option<TileTerrainId>],
        width: u32,
        height: u32,
        origin: Coord,
        layer_seed: u64,
    ) -> Result<Vec<ResolvedAutoLayer>, TileSetAssetError> {
        let grid = self.grid(cells, width, height, origin)?;
        if self.layers.is_empty() {
            return Ok(vec![self.resolve_grid(
                &grid,
                None,
                layer_seed,
                |_, _| None,
            )?]);
        }
        self.layers
            .iter()
            .map(|layer| self.resolve_grid(&grid, Some(layer), layer_seed, |_, _| None))
            .collect()
    }

    /// For a logical rectangle [0,W) × [0,H) relative to `origin`, visual SW anchors
    /// cover [-1,W) × [-1,H). Thus the output starts at `origin - (1, 1)` and has
    /// (W+1) × (H+1) cells. Anchor (x,y) reads (x,y), (x+1,y), (x,y+1), (x+1,y+1)
    /// in SW, SE, NW, NE order and renders at (x+0.5,y+0.5).
    pub fn resolve_dual_grid_layer(
        &self,
        layer_id: u16,
        cells: &[Option<TileTerrainId>],
        width: u32,
        height: u32,
        origin: Coord,
        layer_seed: u64,
    ) -> Result<ResolvedAutoLayer, TileSetAssetError> {
        let layer = self
            .layers
            .iter()
            .find(|l| l.id == layer_id && l.topology == TileGridTopology::DualGrid)
            .ok_or(InvalidTerrainRules("expected a dual-grid layer"))?;
        let grid = self.grid(cells, width, height, origin)?;
        self.resolve_grid(&grid, Some(layer), layer_seed, |_, _| None)
    }

    fn resolve_grid(
        &self,
        grid: &Grid<'_>,
        layer: Option<&TileAutoLayerDef>,
        seed: u64,
        mut outer: impl FnMut(i32, i32) -> Option<TileTerrainId>,
    ) -> Result<ResolvedAutoLayer, TileSetAssetError> {
        let layer_id = layer.map_or(0, |l| l.id);
        let topology = layer.map_or(TileGridTopology::Standard, |l| l.topology);
        let (origin, width, height) = match topology {
            TileGridTopology::Standard => (grid.origin, grid.width, grid.height),
            TileGridTopology::DualGrid => {
                if grid.cells.is_empty() {
                    return Err(InvalidTerrainGrid);
                }
                (
                    translate(grid.origin, (-1, -1)).ok_or(InvalidTerrainGrid)?,
                    grid.width.checked_add(1).ok_or(InvalidTerrainGrid)?,
                    grid.height.checked_add(1).ok_or(InvalidTerrainGrid)?,
                )
            }
        };
        let count = (width as usize)
            .checked_mul(height as usize)
            .ok_or(InvalidTerrainGrid)?;
        let mut cells = Vec::new();
        cells.try_reserve_exact(count)?;
        for i in 0..count {
            let coord = (
                origin
                    .0
                    .checked_add_unsigned((i % width as usize) as u32)
                    .ok_or(InvalidTerrainGrid)?,
                origin
                    .1
                    .checked_add_unsigned((i / width as usize) as u32)
                    .ok_or(InvalidTerrainGrid)?,
            );
            let mut unknown = None;
            let tile = self.solve(
                layer_id,
                coord,
                |offset| {
                    let pos = translate(coord, offset)?;
                    grid.get(pos).unwrap_or_else(|| {
                        let id = outer(pos.0, pos.1)?;
                        if !self.contains_terrain(id) {
                            unknown = Some(id);
                        }
                        Some(id)
                    })
                },
                seed,
            );
            if let Some(id) = unknown {
                return Err(TileSetAssetError::UnknownTerrain(id));
            }
            cells.push(tile);
        }
        Ok(ResolvedAutoLayer {
            layer_id,
            topology,
            z_order_offset: layer.map_or(0, |l| l.z_order_offset),
            origin,
            width,
            height,
            cells,
        })
    }
}

impl TileSetAsset {
    /// Resolves the logical rectangle on standard layer zero, with empty surroundings.
    pub fn resolve_terrain_grid(
        &self,
        cells: &[Option<TileTerrainId>],
        width: u32,
        height: u32,
        origin: Coord,
        layer_seed: u64,
    ) -> Result<Vec<Option<ResolvedRuleTile>>, TileSetAssetError> {
        self.resolve_terrain_grid_with_halo(cells, width, height, origin, layer_seed, |_, _| None)
    }

    /// Queries the outer halo at signed world coordinates as needed, up to radius three.
    pub fn resolve_terrain_grid_with_halo(
        &self,
        cells: &[Option<TileTerrainId>],
        width: u32,
        height: u32,
        origin: Coord,
        layer_seed: u64,
        outer_neighbor: impl FnMut(i32, i32) -> Option<TileTerrainId>,
    ) -> Result<Vec<Option<ResolvedRuleTile>>, TileSetAssetError> {
        let lookup = self.rule_lookup()?;
        let grid = lookup.grid(cells, width, height, origin)?;
        Ok(lookup
            .resolve_grid(&grid, None, layer_seed, outer_neighbor)?
            .cells)
    }
}
