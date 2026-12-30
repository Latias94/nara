use super::*;
use nara_nav::NavMeshTile3d;

#[derive(Default)]
pub(crate) struct NavCheckpoint {
    installed: GridMapNavOwners3d,
    tiles: BTreeMap<NavTileCoord, NavMeshTile3d>,
    states: BTreeMap<Entity, (Option<GridMapNavBridgeConfig>, GridMapTacticalState)>,
}

impl GridMapTacticalState {
    fn snapshot(&self) -> Self {
        Self {
            graph: self.graph.clone(),
            generation: self.generation,
            config: self.config,
            frame: self.frame,
            tokens: self.tokens.clone(),
            owners: self.owners.clone(),
            last_error: None,
        }
    }
}

impl NavCheckpoint {
    pub(crate) fn capture(world: &World, maps: impl Iterator<Item = Entity>) -> Self {
        let installed = world
            .get_resource::<GridMapNavOwners3d>()
            .cloned()
            .unwrap_or_default();
        let mut tiles = BTreeMap::new();
        if let Some(grid) = world.get_resource::<TiledNavMesh3d>() {
            let view = grid.view();
            for (&coord, &owner) in installed.0.values().flatten() {
                if view.tile_owner(coord.into()) == Some(owner)
                    && let Some(tile) = grid.tile(coord)
                {
                    tiles.insert(coord, tile.clone());
                }
            }
        }
        let states = maps
            .filter_map(|id| {
                let state = world.get::<GridMapTacticalState>(id)?;
                Some((
                    id,
                    (
                        world.get::<GridMapNavBridgeConfig>(id).copied(),
                        state.snapshot(),
                    ),
                ))
            })
            .collect();
        Self {
            installed,
            tiles,
            states,
        }
    }

    // A single replacement admits all incoming and withdrawing tiles atomically.
    // Only tiles that still belong to the live bridge may be replaced.
    pub(crate) fn restore_tiles(
        &self,
        world: &mut World,
    ) -> Result<GridMapNavOwners3d, GridMapNavError> {
        let current: Owners = world
            .get_resource::<GridMapNavOwners3d>()
            .into_iter()
            .flat_map(|maps| maps.0.values().flatten())
            .map(|(&c, &o)| (c, o))
            .collect();
        let mut restored = self.installed.clone();
        if self.tiles.is_empty() && current.is_empty() {
            return Ok(restored);
        }
        let mut grid = world
            .get_resource_mut::<TiledNavMesh3d>()
            .ok_or(GridMapNavError::Stale)?;
        let view = grid.view();
        let mut incoming = BTreeMap::new();
        let mut outgoing = Vec::new();
        for (&coord, &previous) in &current {
            if view.tile_owner(coord.into()) == Some(previous) && !self.tiles.contains_key(&coord) {
                outgoing.push((coord, previous));
            }
        }
        for (&coord, &saved) in restored.0.values().flatten() {
            let Some(tile) = self.tiles.get(&coord) else {
                continue;
            };
            if let Some(live) = grid.tile(coord) {
                let actual = view.tile_owner(coord.into());
                if actual.is_none() || actual != current.get(&coord).copied() {
                    return Err(GridMapNavError::TileConflict(coord));
                }
                if actual == Some(saved) && live.mesh().digest() == tile.mesh().digest() {
                    continue;
                }
            }
            incoming.insert(coord, saved);
        }
        let Some(&owner) = incoming
            .values()
            .next()
            .or_else(|| outgoing.first().map(|(_, o)| o))
        else {
            return Ok(restored);
        };
        grid.prepare_tile_replacement(
            incoming.keys().map(|&c| (c, self.tiles[&c].clone())),
            owner,
            outgoing,
        )?;
        if let Err(error) = grid.decide_batch(true) {
            let _ = grid.decide_batch(false);
            return Err(NavTileError::Publication(error).into());
        }
        // A tile transaction carries one owner. Reapply distinct saved identities to
        // the already validated geometry while the world is still exclusively held.
        // If revisions are exhausted the atomic replacement remains authoritative.
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for (coord, saved) in incoming {
            if saved != owner {
                groups
                    .entry((saved.region, saved.instance, saved.generation))
                    .or_default()
                    .push(coord);
            }
        }
        for ((region, instance, generation), coords) in groups {
            let saved = TileOwner {
                region,
                instance,
                generation,
            };
            let tiles = coords.iter().map(|&c| (c, self.tiles[&c].clone()));
            if grid.prepare_tile_replacement(tiles, saved, []).is_ok() {
                if grid.decide_batch(true).is_ok() {
                    continue;
                }
                let _ = grid.decide_batch(false);
            }
            for (&coord, bound) in restored.0.values_mut().flatten() {
                if coords.binary_search(&coord).is_ok() {
                    *bound = owner;
                }
            }
        }
        Ok(restored)
    }

    pub(crate) fn restore_state(
        &self,
        world: &mut World,
        id: Entity,
        installed: &GridMapNavOwners3d,
    ) {
        let Some((config, saved)) = self.states.get(&id) else {
            world
                .entity_mut(id)
                .remove::<(GridMapNavBridgeConfig, GridMapTacticalState)>();
            return;
        };
        let mut state = saved.snapshot();
        if let Some(owners) = installed.0.get(&id) {
            state.owners.clone_from(owners);
        }
        // Retain old revisions for pending edits. Only local ABA fields change.
        let epoch = world.get::<GridMap3d>(id).unwrap().publication_epoch();
        for token in state.tokens.values_mut() {
            (token.map_incarnation, token.rollback_epoch) = epoch;
        }
        let mut entity = world.entity_mut(id);
        if let Some(config) = config {
            entity.insert(*config);
        } else {
            entity.remove::<GridMapNavBridgeConfig>();
        }
        entity.insert(state);
    }
}
