use std::sync::Arc;

use nara_asset::tilemap::{TILE_NEIGHBOR_OFFSETS, TileRuleLookup};

use super::{
    TileCell, TileCoord, TileIndex, TileSetAsset, TileSetAssetError, TileTerrainId, Tilemap,
};

pub(super) struct TerrainRefresh {
    rules: Arc<TileRuleLookup<'static>>,
    seed: u64,
    tiles: Vec<(TileCoord, TileIndex)>,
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
                && self.get_cell(coord).is_none_or(|cell| cell.tile != tile)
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
    ) -> Option<TileIndex> {
        let terrain = self.terrain_at(coord)?;
        let neighbors = TILE_NEIGHBOR_OFFSETS
            .map(|offset| offset_coord(coord, offset).and_then(|cell| self.terrain_at(cell)));
        rules.resolve_rule_tile_at(terrain, neighbors, (coord.x, coord.y), seed)
    }

    fn apply_terrain_tile(&mut self, coord: TileCoord, tile: TileIndex) {
        let current = self.get_cell(coord).copied();
        if current.is_none_or(|cell| cell.tile != tile) {
            let mut cell = current.unwrap_or_else(|| TileCell::new(tile));
            cell.tile = tile;
            self.set_cell_value(coord, cell);
        }
    }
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
mod tests {
    use super::*;
    use crate::tilemap::{
        TileAtlasLayout, TileAutotileRule, TileDefinition, TileNeighborMatch, TileRuleCandidate,
        TileRuleNeighbors, TileTerrain,
    };
    use nara_core::{Color, Vec2};

    const LAND: TileTerrainId = TileTerrainId(0);
    const SAND: TileTerrainId = TileTerrainId(1);

    fn tileset() -> TileSetAsset {
        TileSetAsset {
            image: "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
            layout: TileAtlasLayout::grid(Vec2::ONE, 2, 1),
            sampler: Default::default(),
            tiles: vec![TileDefinition::default(); 2],
            terrains: ["land", "sand"]
                .map(|name| TileTerrain {
                    name: name.into(),
                    default_tile: TileIndex(0),
                })
                .to_vec(),
            rules: vec![TileAutotileRule {
                terrain: LAND,
                priority: 0,
                neighbors: TileRuleNeighbors {
                    ne: TileNeighborMatch::SameTerrain,
                    ..Default::default()
                },
                candidates: vec![TileRuleCandidate {
                    tile: TileIndex(1),
                    weight: 1,
                }],
            }],
        }
    }

    #[test]
    fn paint_and_erase_refresh_only_changed_chunks_across_diagonal_border() {
        let mut map = Tilemap::default();
        let tileset = tileset();
        let previous = TileCoord::new(31, 31);
        let edited = TileCoord::new(32, 32);
        let unchanged = [
            TileCoord::new(31, 32),
            TileCoord::new(32, 31),
            TileCoord::new(-32, -32),
        ];
        let tint = Color::rgb(0.3, 0.2, 0.1);
        map.set_cell(previous, TileCell::new(TileIndex(0)).with_color(tint));
        for coord in std::iter::once(previous).chain(unchanged) {
            map.set_terrain(coord, Some(LAND), &tileset).unwrap();
        }
        map.clear_dirty_chunks();
        let collect = |map: &Tilemap| {
            map.dirty_chunks()
                .map(|chunk| chunk.coord)
                .collect::<Vec<_>>()
        };
        for terrain in [Some(LAND), None] {
            assert!(map.set_terrain(edited, terrain, &tileset).unwrap());
            let expected = TileIndex(u32::from(terrain.is_some()));
            assert_eq!(
                map.get_cell(previous),
                Some(&TileCell::new(expected).with_color(tint))
            );
            assert_eq!(collect(&map), [previous.chunk(), edited.chunk()]);
            map.clear_dirty_chunks();
            assert!(!map.set_terrain(edited, terrain, &tileset).unwrap());
            assert!(collect(&map).is_empty());
        }
        assert_eq!(map.get_cell(edited), None);
    }

    #[test]
    fn equivalent_terrain_and_coordinate_limits_keep_tile_revisions() {
        let mut map = Tilemap::default();
        let tileset = tileset();
        let edge = TileCoord::new(i32::MAX, i32::MAX);
        let opposite = TileCoord::new(i32::MIN, i32::MIN);
        map.set_terrain(edge, Some(LAND), &tileset).unwrap();
        map.set_terrain(opposite, Some(LAND), &tileset).unwrap();
        assert_eq!(map.get_cell(edge).unwrap().tile, TileIndex(0));
        map.clear_dirty_chunks();
        assert!(map.set_terrain(edge, Some(SAND), &tileset).unwrap());
        assert_eq!(map.terrain_at(edge), Some(SAND));
        assert!(map.dirty_chunks().next().is_none());
        assert!(
            map.set_terrain(edge, Some(TileTerrainId(9)), &tileset)
                .is_err()
        );
        assert_eq!(map.terrain_at(edge), Some(SAND));
    }

    #[test]
    fn manual_cell_edits_clear_terrain_and_refresh_across_chunk_borders() {
        let mut map = Tilemap::default();
        let tileset = tileset();
        let cell = TileCoord::new(31, 31);
        let southwest = TileCoord::new(30, 30);
        let northeast = TileCoord::new(32, 32);
        for coord in [southwest, cell, northeast] {
            map.set_terrain(coord, Some(LAND), &tileset).unwrap();
        }
        assert_eq!(map.get_cell(cell).unwrap().tile, TileIndex(1));
        assert_eq!(map.get_cell(southwest).unwrap().tile, TileIndex(1));

        map.remove_cell(cell).unwrap();
        assert_eq!(map.terrain_at(cell), None);
        assert_eq!(map.get_cell(southwest).unwrap().tile, TileIndex(0));
        map.set_terrain(northeast, None, &tileset).unwrap();
        map.set_terrain(northeast, Some(LAND), &tileset).unwrap();
        assert!(map.get_cell(cell).is_none());
        assert!(map.set_terrain(cell, Some(LAND), &tileset).unwrap());
        assert_eq!(map.get_cell(cell).unwrap().tile, TileIndex(1));
        assert_eq!(map.get_cell(southwest).unwrap().tile, TileIndex(1));

        let manual = TileCell::new(TileIndex(0)).with_color(Color::BLACK);
        map.set_cell(cell, manual);
        assert_eq!(map.terrain_at(cell), None);
        assert_eq!(map.get_cell(southwest).unwrap().tile, TileIndex(0));
        map.set_terrain(northeast, None, &tileset).unwrap();
        map.set_terrain(northeast, Some(LAND), &tileset).unwrap();
        assert_eq!(map.get_cell(cell), Some(&manual));
        assert!(map.set_terrain(cell, Some(LAND), &tileset).unwrap());
        assert_eq!(map.get_cell(cell).unwrap().tile, TileIndex(1));
    }
}
