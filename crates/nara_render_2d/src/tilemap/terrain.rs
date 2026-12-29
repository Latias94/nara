use std::sync::Arc;

use nara_asset::tilemap::{ResolvedRuleTile, TILE_NEIGHBOR_OFFSETS, TileRuleLookup};

use super::{TileCell, TileCoord, TileSetAsset, TileSetAssetError, TileTerrainId, Tilemap};

pub(super) struct TerrainRefresh {
    rules: Arc<TileRuleLookup<'static>>,
    seed: u64,
    tiles: Vec<(TileCoord, ResolvedRuleTile)>,
}

impl Tilemap {
    /// Returns the painted terrain independently of the tile selected by its rules.
    #[must_use]
    pub fn terrain_at(&self, coord: TileCoord) -> Option<TileTerrainId> {
        self.terrains.get(&coord).copied()
    }

    /// Paints or erases a terrain cell using the resident tileset. Returns whether the
    /// terrain changed. All affected neighbors are resolved from the new terrain state,
    /// and only chunks with actual tile changes receive a new revision.
    pub fn set_terrain(
        &mut self,
        coord: TileCoord,
        terrain: Option<TileTerrainId>,
        tileset: &TileSetAsset,
    ) -> Result<bool, TileSetAssetError> {
        if let Some(terrain) = terrain {
            check_terrain(tileset, terrain)?;
        }
        if self
            .terrain_rules
            .as_ref()
            .is_none_or(|rules| !rules.matches_tileset(tileset))
        {
            self.refresh_terrain_tiles(tileset, self.terrain_seed)?;
        }
        if self.terrain_at(coord) == terrain {
            return Ok(false);
        }
        if let Some(terrain) = terrain {
            self.terrains.insert(coord, terrain);
        } else {
            self.terrains.remove(&coord);
            self.remove_cell_value(coord);
        }
        self.refresh_terrain_neighbors(coord);
        Ok(true)
    }

    pub(super) fn clear_terrain_ownership(&mut self, coord: TileCoord) {
        if self.terrains.remove(&coord).is_some() {
            self.refresh_terrain_neighbors(coord);
        }
    }

    fn refresh_terrain_neighbors(&mut self, coord: TileCoord) {
        let Some(rules) = self.terrain_rules.clone() else {
            return;
        };
        let affected = std::iter::once(coord).chain(
            TILE_NEIGHBOR_OFFSETS
                .into_iter()
                .filter_map(|offset| offset_coord(coord, offset)),
        );
        for cell in affected {
            if let Some(tile) = self.resolve_terrain_cell(cell, &rules, self.terrain_seed) {
                self.apply_terrain_tile(cell, tile);
            }
        }
    }

    /// Refreshes already painted cells after a tileset or layer seed change. The new tileset
    /// must still define all painted terrain IDs. Unchanged tiles keep their chunk revisions.
    pub fn refresh_terrain_tiles(
        &mut self,
        tileset: &TileSetAsset,
        seed: u64,
    ) -> Result<(), TileSetAssetError> {
        let refresh = self.prepare_terrain_refresh(tileset, seed)?;
        self.apply_terrain_refresh(refresh);
        Ok(())
    }

    fn terrain_rules_for(
        &self,
        tileset: &TileSetAsset,
    ) -> Result<Arc<TileRuleLookup<'static>>, TileSetAssetError> {
        if let Some(rules) = self
            .terrain_rules
            .as_ref()
            .filter(|rules| rules.matches_tileset(tileset))
        {
            return Ok(Arc::clone(rules));
        }
        Ok(Arc::new(tileset.rule_lookup()?.into_owned()))
    }

    pub(super) fn prepare_terrain_refresh(
        &self,
        tileset: &TileSetAsset,
        seed: u64,
    ) -> Result<TerrainRefresh, TileSetAssetError> {
        let rules = self.terrain_rules_for(tileset)?;
        let mut tiles = Vec::new();
        for (&coord, &terrain) in &self.terrains {
            if !rules.contains_terrain(terrain) {
                return Err(TileSetAssetError::UnknownTerrain(terrain));
            }
            if let Some(tile) = self.resolve_terrain_cell(coord, &rules, seed)
                && self
                    .get_cell(coord)
                    .is_none_or(|cell| !matches_tile(cell, tile))
            {
                tiles.try_reserve(1)?;
                tiles.push((coord, tile));
            }
        }
        Ok(TerrainRefresh { rules, seed, tiles })
    }

    pub(super) fn apply_terrain_refresh(&mut self, refresh: TerrainRefresh) {
        self.terrain_rules = Some(refresh.rules);
        self.terrain_seed = refresh.seed;
        for (coord, tile) in refresh.tiles {
            self.apply_terrain_tile(coord, tile);
        }
    }

    fn resolve_terrain_cell(
        &self,
        coord: TileCoord,
        rules: &TileRuleLookup<'_>,
        seed: u64,
    ) -> Option<ResolvedRuleTile> {
        let terrain = self.terrain_at(coord)?;
        let neighbors = TILE_NEIGHBOR_OFFSETS
            .map(|offset| offset_coord(coord, offset).and_then(|cell| self.terrain_at(cell)));
        rules.resolve_rule_tile_at(terrain, neighbors, (coord.x, coord.y), seed)
    }

    fn apply_terrain_tile(&mut self, coord: TileCoord, tile: ResolvedRuleTile) {
        let current = self.get_cell(coord).copied();
        if current
            .as_ref()
            .is_none_or(|cell| !matches_tile(cell, tile))
        {
            let mut cell = current.unwrap_or_else(|| TileCell::new(tile.tile));
            cell.tile = tile.tile;
            cell.flip_x = tile.transform.flip_h;
            cell.flip_y = tile.transform.flip_v;
            cell.rotation = tile.transform.rotation;
            self.set_cell_value(coord, cell);
        }
    }
}

fn matches_tile(cell: &TileCell, resolved: ResolvedRuleTile) -> bool {
    cell.tile == resolved.tile
        && cell.flip_x == resolved.transform.flip_h
        && cell.flip_y == resolved.transform.flip_v
        && cell.rotation == resolved.transform.rotation
}

fn offset_coord(coord: TileCoord, (dx, dy): (i32, i32)) -> Option<TileCoord> {
    Some(TileCoord::new(
        coord.x.checked_add(dx)?,
        coord.y.checked_add(dy)?,
    ))
}

fn check_terrain(tileset: &TileSetAsset, terrain: TileTerrainId) -> Result<(), TileSetAssetError> {
    if usize::from(terrain.0) >= tileset.terrains.len() {
        return Err(TileSetAssetError::UnknownTerrain(terrain));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/tilemap/terrain/tests.rs"]
mod tests;
