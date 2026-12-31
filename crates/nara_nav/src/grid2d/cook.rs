//! Runtime grid products. Keep classification identical across full and incremental cooks.
use super::{GlobalGridCell, GridNav2d, GridProjection};
use crate::{NavMesh2dAsset, NavMeshError};
use hodox::{
    filter::{AREA_COUNT, NavAreaId},
    identity::{AgentProfile, TileCoord, WallClearanceConvention},
};
use hodox_cook::{self as cook, TileBakeResult2d, TileGridSpec, Tilemap2d, TilemapMeshMode};
use std::collections::BTreeMap;

impl GridNav2d {
    pub(crate) fn area_map(
        &self,
        mask: u32,
        profile: AgentProfile,
        clearance: WallClearanceConvention,
    ) -> Result<Tilemap2d, NavMeshError> {
        let width = self.width() as usize;
        let height = self.height() as usize;
        let data = |i: usize| {
            self.grid
                .get_cell(GlobalGridCell::new((i % width) as i32, (i / width) as i32))
                .filter(|d| d.is_passable(mask))
                .map(|d| (d.area_mask, d.cost))
        };
        // Reserve a single-bit area's own index first. Prefer its default cost
        // if present, then assign additional classes in sorted order.
        let mut classes = BTreeMap::new();
        for key in (0..width * height).filter_map(data) {
            classes.insert(key, None);
            if classes.len() > AREA_COUNT {
                return Err(NavMeshError::TooManyGridAreas);
            }
        }
        let mut used = 0u64;
        for (&(bits, cost), id) in &mut classes {
            if bits.is_power_of_two() && cost == 10 {
                *id = NavAreaId::new(bits.trailing_zeros() as u8);
                used |= u64::from(bits);
            }
        }
        for (&(bits, _), id) in &mut classes {
            if bits.is_power_of_two() && used & u64::from(bits) == 0 {
                *id = NavAreaId::new(bits.trailing_zeros() as u8);
                used |= u64::from(bits);
            }
        }
        let mut costs = [1.; AREA_COUNT];
        for (&(_, cost), id) in &mut classes {
            let area = id.get_or_insert_with(|| {
                let slot = used.trailing_ones();
                used |= 1 << slot;
                NavAreaId::new(slot as u8).unwrap()
            });
            costs[area.index()] = f64::from(cost) / 10.;
        }
        let cells = (0..width * height)
            .map(|i| data(i).and_then(|key| classes[&key]))
            .collect();
        Ok(Tilemap2d {
            width,
            height,
            origin: [0.; 2],
            cell_size: [1.; 2],
            cells,
            profile,
            wall_clearance: clearance,
            area_costs: costs,
        })
    }

    /// Compile admitted (area mask, entry cost) pairs into up to 64 distinct areas.
    /// A cost of 10 is unit cost. Single-bit masks retain their bit index when
    /// unambiguous. Additional IDs are local to the product. Hex and diamond
    /// sources use Hodox's indexed per-cell slicer regardless of merge mode.
    pub fn compile_nav_mesh(
        &self,
        area_mask: u32,
        grid: TileGridSpec,
        mode: TilemapMeshMode,
        profile: AgentProfile,
        clearance: WallClearanceConvention,
    ) -> Result<NavMesh2dAsset, NavMeshError> {
        let mut map = self.area_map(area_mask, profile, clearance)?;
        let bundle = match self.projection() {
            GridProjection::Orthogonal { origin, cell_size } => {
                map.origin = [origin.x, origin.y];
                map.cell_size = [cell_size.x, cell_size.y];
                cook::compile_tilemap_2d(&map, grid, mode)?
            }
            GridProjection::IsoDiamond { origin, tile_size } => {
                let mut raw = cook::compile_tilemap_2d_to_raw(&map)?;
                for p in &mut raw.vertices {
                    let [x, y] = *p;
                    *p = [
                        origin.x + (x - y) * 0.5 * tile_size.x,
                        origin.y + (x + y) * 0.5 * tile_size.y,
                    ];
                }
                raw.compile(grid)?
            }
            GridProjection::HexPointy { origin, radius }
            | GridProjection::HexFlat { origin, radius } => {
                let orientation = if matches!(self.projection(), GridProjection::HexPointy { .. }) {
                    cook::HexOrientation::Pointy
                } else {
                    cook::HexOrientation::Flat
                };
                let cells = map
                    .cells
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, id)| {
                        Some(([(i % map.width) as i32, (i / map.width) as i32], id?))
                    })
                    .collect();
                cook::compile_hex_tilemap_2d(
                    &cook::HexTilemap2d {
                        orientation,
                        origin: [origin.x, origin.y],
                        radius,
                        cells,
                        profile,
                        wall_clearance: clearance,
                        area_costs: map.area_costs,
                    },
                    grid,
                )?
            }
        };
        NavMesh2dAsset::from_bundle(bundle)
    }

    /// Compile this complete orthogonal chunk on layer zero. The grid and
    /// coordinate determine placement independently of the local origin.
    /// A fully blocked chunk has no tile and no border witnesses.
    pub fn compile_nav_tile(
        &self,
        area_mask: u32,
        coord: TileCoord,
        grid: TileGridSpec,
        mode: TilemapMeshMode,
        profile: AgentProfile,
        clearance: WallClearanceConvention,
    ) -> Result<TileBakeResult2d, NavMeshError> {
        let GridProjection::Orthogonal { cell_size, .. } = self.projection() else {
            return Err(NavMeshError::InvalidTileGrid);
        };
        let map = self.area_map(area_mask, profile, clearance)?;
        let chunk = cook::TilemapChunk2d {
            width: map.width,
            height: map.height,
            coord,
            cell_size: [cell_size.x, cell_size.y],
            layer_id: 0,
            cells: map.cells,
            area_costs: map.area_costs,
            profile,
            wall_clearance: clearance,
        };
        Ok(cook::compile_tilemap_2d_tile(&chunk, grid, mode)?)
    }
}
