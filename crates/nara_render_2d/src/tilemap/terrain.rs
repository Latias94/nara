use super::{
    LogicalTile, TileAutoLayerDef, TileCell, TileCoord, TileDefinition, TileGridTopology, TileRect,
    TileSetAsset, TileSetAssetError, TileTerrainId, Tilemap, TilemapMutationLog, TilemapSnapshot,
    TilemapTerrainConfig,
};
use nara_asset::tilemap::{ResolvedRuleTile, TilePoint};
use nara_core::Color;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Debug, Clone, PartialEq)]
pub(super) struct VisualPlane {
    pub def: TileAutoLayerDef,
    pub cells: BTreeMap<TileCoord, TileCell>,
}

pub(super) struct TerrainRefresh {
    config: Arc<TilemapTerrainConfig>,
    inputs: Vec<(TilePoint, LogicalTile, TileDefinition)>,
}

impl TerrainRefresh {
    pub(super) fn prepare(
        asset: &TileSetAsset,
        seed: u64,
        bounds: Option<TileRect>,
        owners: impl Iterator<Item = (TilePoint, TileTerrainId, Color)>,
    ) -> Result<Self, TileSetAssetError> {
        let lookup = Arc::new(asset.rule_lookup()?.into_owned());
        let mut layers = asset.auto_layers.clone();
        if layers.is_empty() {
            layers.push(TileAutoLayerDef {
                id: 0,
                name: String::new(),
                topology: TileGridTopology::Standard,
                z_order_offset: 0,
            });
        }
        // Equal offsets retain authored painter order.
        layers.sort_by_key(|def| def.z_order_offset);
        if let Some(bounds) = bounds
            && layers
                .iter()
                .any(|d| d.topology == TileGridTopology::DualGrid)
            && (bounds.min.0 == i32::MIN || bounds.min.1 == i32::MIN)
        {
            return Err(TileSetAssetError::InvalidTerrainGrid);
        }
        let mut inputs = Vec::new();
        for (point, id, color) in owners {
            let terrain = asset
                .terrains
                .get(usize::from(id.0))
                .ok_or(TileSetAssetError::UnknownTerrain(id))?;
            inputs.try_reserve(1)?;
            inputs.push((
                point,
                LogicalTile::Terrain {
                    id,
                    group_mask: terrain.group_mask,
                    color,
                },
                terrain.logical_collision(),
            ));
        }
        Ok(Self {
            config: Arc::new(TilemapTerrainConfig {
                lookup,
                layers: layers.into(),
                seed,
                bounds,
            }),
            inputs,
        })
    }
}

fn visual_cell(tile: ResolvedRuleTile, color: Color) -> TileCell {
    TileCell::new(tile.tile)
        .with_flip(tile.transform.flip_h, tile.transform.flip_v)
        .with_rotation(tile.transform.rotation)
        .with_color(color)
}

fn resolve(
    state: &TilemapSnapshot,
    config: &TilemapTerrainConfig,
    def: &TileAutoLayerDef,
    point: TilePoint,
) -> Option<TileCell> {
    if def.topology == TileGridTopology::DualGrid {
        // Finite layers include empty edge masks. A sparse, unbounded runtime
        // map has no infinite background, so cover the union of painted corners.
        let covered = if let Some(bounds) = config.bounds {
            TileRect {
                min: (bounds.min.0 - 1, bounds.min.1 - 1),
                ..bounds
            }
            .contains(point)
        } else {
            false
        };
        if !covered
            && ![(0, 0), (0, 1), (1, 0), (1, 1)]
                .into_iter()
                .any(|(dx, dy)| {
                    point
                        .0
                        .checked_add(dx)
                        .zip(point.1.checked_add(dy))
                        .is_some_and(|p| state.terrain_at(p).is_some())
                })
        {
            return None;
        }
    }
    let tile =
        config
            .lookup
            .resolve_layer_cell(def.id, point, |p| state.terrain_at(p), config.seed)?;
    let color = match state.logical_cell(point) {
        Some(LogicalTile::Terrain { color, .. }) if def.topology == TileGridTopology::Standard => {
            color
        }
        _ => Color::WHITE,
    };
    Some(visual_cell(tile, color))
}

impl Tilemap {
    pub(super) fn same_inputs(&self, other: &Self) -> bool {
        let a = self.checkpoint();
        let b = other.mutations.snapshot();
        a.terrain == b.terrain
            && a.definitions == b.definitions
            && a.logical_cells().eq(b.logical_cells())
    }
    pub fn checkpoint(&self) -> TilemapSnapshot {
        self.mutations.checkpoint()
    }
    pub fn restore_checkpoint(&mut self, saved: &TilemapSnapshot) {
        self.mutations.restore(saved);
        self.sync_visual_layers();
    }
    pub(super) fn restore_visuals(
        world: &mut nara_ecs::World,
        entity: nara_ecs::Entity,
        log: &TilemapMutationLog,
    ) {
        #[cfg(feature = "tilemap-source-hydration")]
        super::hydration::restore_tracking(world, entity, log);
        if let Some(mut map) = world.get_mut::<Self>(entity) {
            map.mutations = log.clone();
            map.sync_visual_layers();
        }
    }
    /// Rebuild cached manual and rule planes from the shared logical checkpoint.
    /// Visual revisions stay monotonic even when simulation time rewinds.
    pub fn sync_visual_layers(&mut self) {
        let log = self.mutations.clone();
        self.rebuild_visuals(&mut log.snapshot());
    }
    pub(crate) fn visuals_current(&self, epoch: u64) -> bool {
        self.visual_epoch == epoch
    }
    pub(crate) fn needs_visual_sync(&self) -> bool {
        !self.visuals_current(self.mutations.epoch())
    }
    pub(super) fn reconcile_visuals(&mut self, state: &mut TilemapSnapshot) {
        if !self.visuals_current(state.epoch()) {
            self.rebuild_visuals(state);
        }
    }
    fn rebuild_visuals(&mut self, state: &mut TilemapSnapshot) {
        self.tile_size = state.tile_size();
        let mut manual = BTreeMap::new();
        for ((x, y), cell) in state.logical_cells() {
            if let LogicalTile::Manual {
                tile,
                transform,
                color,
            } = cell
            {
                manual.insert(
                    TileCoord::new(x, y),
                    visual_cell(ResolvedRuleTile { tile, transform }, color),
                );
            }
        }
        self.replace_plane(state, None, manual);
        self.rebuild_planes(state);
        self.visual_epoch = state.epoch();
    }
    pub fn terrain_at(&self, coord: TileCoord) -> Option<TileTerrainId> {
        self.mutations.snapshot().terrain_at(coord.point())
    }
    pub fn terrain_seed(&self) -> u64 {
        self.mutations
            .snapshot()
            .terrain
            .as_ref()
            .map_or(0, |c| c.seed)
    }
    /// Back to front, with declaration order breaking ties.
    pub fn auto_layers(&self) -> impl Iterator<Item = &TileAutoLayerDef> {
        self.planes.iter().map(|p| &p.def)
    }
    pub fn auto_cell(&self, layer_id: u16, coord: TileCoord) -> Option<&TileCell> {
        self.planes
            .iter()
            .find(|p| p.def.id == layer_id)?
            .cells
            .get(&coord)
    }
    pub fn set_terrain(
        &mut self,
        coord: TileCoord,
        terrain: Option<TileTerrainId>,
        tileset: &TileSetAsset,
    ) -> Result<bool, TileSetAssetError> {
        if let Some(id) = terrain
            && usize::from(id.0) >= tileset.terrains.len()
        {
            return Err(TileSetAssetError::UnknownTerrain(id));
        }
        let log = self.mutations.clone();
        let stale = log
            .snapshot()
            .terrain
            .as_ref()
            .is_none_or(|c| !c.lookup.matches_tileset(tileset));
        if stale {
            self.refresh_terrain_tiles(tileset, self.terrain_seed())?;
        }
        let mut state = log.snapshot();
        self.reconcile_visuals(&mut state);
        let point = coord.point();
        if state.terrain_at(point) == terrain {
            return Ok(false);
        }
        let color = match state.logical_cell(point) {
            Some(LogicalTile::Terrain { color, .. } | LogicalTile::Manual { color, .. }) => color,
            None => Color::WHITE,
        };
        let (input, collision) = if let Some(id) = terrain {
            let t = &tileset.terrains[usize::from(id.0)];
            (
                Some(LogicalTile::Terrain {
                    id,
                    group_mask: t.group_mask,
                    color,
                }),
                t.logical_collision(),
            )
        } else {
            (None, TileDefinition::default())
        };
        state.set_logical_cell(point, input, collision);
        self.update_visual(&mut state, None, coord, None);
        self.refresh_terrain_neighbors(&mut state, coord);
        Ok(true)
    }

    pub(super) fn refresh_terrain_neighbors(
        &mut self,
        state: &mut TilemapSnapshot,
        coord: TileCoord,
    ) {
        let Some(config) = state.terrain.clone() else {
            return;
        };
        for (index, def) in config.layers.iter().enumerate() {
            for point in config.lookup.affected_visual_cells(def.id, coord.point()) {
                let cell = resolve(state, &config, def, point);
                self.update_visual(state, Some(index), TileCoord::new(point.0, point.1), cell);
            }
        }
    }
    pub fn refresh_terrain_tiles(
        &mut self,
        asset: &TileSetAsset,
        seed: u64,
    ) -> Result<(), TileSetAssetError> {
        let refresh = self.prepare_terrain_refresh(asset, seed)?;
        self.apply_terrain_refresh(Some(refresh));
        Ok(())
    }
    pub(super) fn prepare_terrain_refresh(
        &self,
        asset: &TileSetAsset,
        seed: u64,
    ) -> Result<TerrainRefresh, TileSetAssetError> {
        let state = self.mutations.snapshot();
        let owners = state
            .logical_cells()
            .filter_map(|(point, cell)| match cell {
                LogicalTile::Terrain { id, color, .. } => Some((point, id, color)),
                _ => None,
            });
        TerrainRefresh::prepare(
            asset,
            seed,
            state.terrain.as_ref().and_then(|c| c.bounds),
            owners,
        )
    }
    pub(super) fn apply_terrain_refresh(&mut self, refresh: Option<TerrainRefresh>) {
        let log = self.mutations.clone();
        let mut state = log.snapshot();
        self.reconcile_visuals(&mut state);
        let mut obsolete: BTreeSet<_> = state
            .logical_cells()
            .filter_map(|(p, c)| matches!(c, LogicalTile::Terrain { .. }).then_some(p))
            .collect();
        state.terrain = refresh.as_ref().map(|r| r.config.clone());
        if let Some(refresh) = refresh {
            for (point, cell, collision) in refresh.inputs {
                obsolete.remove(&point);
                state.set_logical_cell(point, Some(cell), collision);
                self.update_visual(&mut state, None, TileCoord::new(point.0, point.1), None);
            }
        }
        for point in obsolete {
            state.set_logical_cell(point, None, TileDefinition::default());
        }
        self.rebuild_planes(&mut state);
    }

    fn rebuild_planes(&mut self, state: &mut TilemapSnapshot) {
        let config = state.terrain.clone();
        let layers = config.as_ref().map_or(&[][..], |c| &*c.layers);
        if !self.auto_layers().eq(layers) {
            for i in 0..self.planes.len() {
                self.replace_plane(state, Some(i), BTreeMap::new());
            }
            self.planes = layers
                .iter()
                .cloned()
                .map(|def| VisualPlane {
                    def,
                    cells: BTreeMap::new(),
                })
                .collect();
        }
        let Some(config) = config.as_deref() else {
            return;
        };
        for (i, def) in layers.iter().enumerate() {
            let mut cells = BTreeMap::new();
            let mut visit = |p| {
                if let Some(cell) = resolve(state, config, def, p) {
                    cells.insert(TileCoord::new(p.0, p.1), cell);
                }
            };
            if let Some(bounds) = config.bounds
                && def.topology == TileGridTopology::DualGrid
            {
                for x in bounds.min.0 - 1..=bounds.max.0 {
                    for y in bounds.min.1 - 1..=bounds.max.1 {
                        visit((x, y));
                    }
                }
            }
            for (point, cell) in state.logical_cells() {
                if !matches!(cell, LogicalTile::Terrain { .. }) {
                    continue;
                }
                if def.topology == TileGridTopology::Standard {
                    visit(point);
                } else if !config.bounds.is_some_and(|b| b.contains(point)) {
                    for anchor in config.lookup.affected_visual_cells(def.id, point) {
                        visit(anchor);
                    }
                }
            }
            self.replace_plane(state, Some(i), cells);
        }
    }
    fn replace_plane(
        &mut self,
        state: &mut TilemapSnapshot,
        index: Option<usize>,
        cells: BTreeMap<TileCoord, TileCell>,
    ) {
        let old = index.map_or(&self.cells, |i| &self.planes[i].cells);
        let removed: Vec<_> = old
            .keys()
            .filter(|key| !cells.contains_key(key))
            .copied()
            .collect();
        for coord in removed {
            self.update_visual(state, index, coord, None);
        }
        for (coord, cell) in cells {
            self.update_visual(state, index, coord, Some(cell));
        }
    }
    pub(super) fn update_visual(
        &mut self,
        state: &mut TilemapSnapshot,
        index: Option<usize>,
        coord: TileCoord,
        cell: Option<TileCell>,
    ) {
        let cells = match index {
            Some(i) => &mut self.planes[i].cells,
            None => &mut self.cells,
        };
        let previous = match cell {
            Some(cell) => cells.insert(coord, cell),
            None => cells.remove(&coord),
        };
        if previous == cell {
            return;
        }
        state.record_visual(coord.point());
        let chunk = self.mark_dirty(coord.chunk());
        chunk.cell_count =
            chunk.cell_count + usize::from(cell.is_some()) - usize::from(previous.is_some());
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tilemap/terrain/tests.rs"]
mod tests;
