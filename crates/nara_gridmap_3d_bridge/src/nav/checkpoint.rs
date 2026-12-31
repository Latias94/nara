use super::*;
use nara_nav::NavMeshTile3d;

#[derive(Default)]
pub(crate) struct NavCheckpoint {
    origin: [f64; 3],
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

fn check_headroom(
    revision: u64,
    incoming: usize,
    reassignments: usize,
    coord: NavTileCoord,
) -> Result<(), NavTileError> {
    incoming
        .checked_add(reassignments)
        .and_then(|n| revision.checked_add(n as u64))
        .map(|_| ())
        .ok_or(NavTileError::GenerationExhausted(coord))
}

fn commit(grid: &mut TiledNavMesh3d) -> Result<(), NavTileError> {
    if let Err(error) = grid.decide_batch(true) {
        let _ = grid.decide_batch(false);
        return Err(NavTileError::Publication(error));
    }
    Ok(())
}

pub(crate) struct RestoredNavigation {
    pub owners: GridMapNavOwners3d,
    pub degraded: Option<GridMapNavError>,
}

fn origin(world: &World) -> WorldOriginOffset3d {
    world
        .get_resource::<WorldOriginOffset3d>()
        .copied()
        .unwrap_or_default()
}

impl NavCheckpoint {
    pub(crate) fn capture(
        world: &World,
        maps: impl Iterator<Item = Entity>,
    ) -> Result<Self, GridMapNavError> {
        let installed = world
            .get_resource::<GridMapNavOwners3d>()
            .cloned()
            .unwrap_or_default();
        let mut tiles = BTreeMap::new();
        let offset = origin(world).accumulated_offset;
        if installed.maps.values().any(|owners| !owners.is_empty()) {
            let grid = world
                .get_resource::<TiledNavMesh3d>()
                .ok_or(GridMapNavError::Stale)?;
            let view = grid.view();
            let projection = view.origin();
            let saved = [projection.x, projection.y, projection.z];
            if saved != offset {
                return Err(GridMapNavError::CheckpointOriginMismatch {
                    saved,
                    current: offset,
                });
            }
            for (&coord, &owner) in installed.maps.values().flatten() {
                let tile = grid.tile(coord).ok_or(GridMapNavError::Stale)?;
                if view.tile_owner(coord.into()) != Some(owner) || tiles.contains_key(&coord) {
                    return Err(GridMapNavError::TileConflict(coord));
                }
                tiles.insert(coord, tile.clone());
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
        Ok(Self {
            origin: offset,
            installed,
            tiles,
            states,
        })
    }

    // A single replacement admits all incoming and withdrawing tiles atomically.
    // Only tiles that still belong to the live bridge may be replaced.
    pub(crate) fn restore_tiles(
        &self,
        world: &mut World,
    ) -> Result<RestoredNavigation, GridMapNavError> {
        let offset = origin(world);
        if offset.accumulated_offset != self.origin {
            return Err(GridMapNavError::CheckpointOriginMismatch {
                saved: self.origin,
                current: offset.accumulated_offset,
            });
        }
        let current: Owners = world
            .get_resource::<GridMapNavOwners3d>()
            .into_iter()
            .flat_map(|registry| registry.maps.values().flatten())
            .map(|(&c, &o)| (c, o))
            .collect();
        let mut restored = RestoredNavigation {
            owners: self.installed.clone(),
            degraded: None,
        };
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
        for (&coord, &saved) in self.installed.maps.values().flatten() {
            let tile = &self.tiles[&coord];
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
        // The host may have just restored the origin resource, before the
        // navigation plugin has run its next projection pass.
        grid.sync_world_origin(&offset);
        let Some(&owner) = incoming
            .values()
            .next()
            .or_else(|| outgoing.first().map(|(_, o)| o))
        else {
            return Ok(restored);
        };
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for (&coord, &saved) in &incoming {
            if saved != owner {
                groups
                    .entry((saved.region, saved.instance, saved.generation))
                    .or_default()
                    .push(coord);
            }
        }
        let follow_up = groups.values().map(Vec::len).sum();
        if let Some(&coord) = incoming.keys().next()
            && !groups.is_empty()
        {
            // Tile generations can also be consumed by queued obstacle work.
            let dirty = grid.dirty_tiles();
            let highest = grid
                .tiles()
                .map(|(_, t)| t.generation())
                .chain(
                    dirty
                        .coordinates()
                        .filter_map(|c| dirty.desired_generation(c)),
                )
                .max()
                .unwrap_or(0);
            check_headroom(highest, incoming.len(), follow_up, coord)?;
            check_headroom(view.topology_revision().0, 1, groups.len(), coord)?;
        }
        // A backend transaction carries a single owner. Validate every owner
        // against the live grid, cancelling each probe before staging the
        // complete geometry and all withdrawals in one portal transaction.
        for (&(region, instance, generation), coords) in &groups {
            let saved = TileOwner {
                region,
                instance,
                generation,
            };
            grid.prepare_batch(coords.iter().map(|&c| (c, self.tiles[&c].clone())), saved)?;
            grid.decide_batch(false)
                .map_err(NavTileError::Publication)?;
        }
        let vacant = incoming.keys().copied().find(|&c| grid.tile(c).is_none());
        let ordered = incoming
            .keys()
            .copied()
            .filter(|&c| Some(c) != vacant)
            .chain(vacant);
        grid.prepare_tile_replacement(
            ordered.map(|c| (c, self.tiles[&c].clone())),
            owner,
            outgoing,
        )?;
        // At a vacant coordinate the public tile accessor exposes the staged
        // generation. Order it last to include retired and hidden revisions.
        if let Some(c) = vacant
            && let Err(error) = check_headroom(grid.tile(c).unwrap().generation(), 0, follow_up, c)
        {
            grid.decide_batch(false)
                .map_err(NavTileError::Publication)?;
            return Err(error.into());
        }
        commit(&mut grid)?;
        for ((region, instance, generation), coords) in groups {
            let saved = TileOwner {
                region,
                instance,
                generation,
            };
            let tiles = coords.iter().map(|&c| (c, self.tiles[&c].clone()));
            if let Err(cause) = grid
                .prepare_batch(tiles, saved)
                .and_then(|()| commit(&mut grid))
            {
                // A backend failure after the atomic geometry commit cannot be
                // rolled back here. Keep all three domains aligned and report it.
                restored
                    .degraded
                    .get_or_insert(GridMapNavError::OwnerRestoreDegraded {
                        coord: coords[0],
                        expected: saved,
                        actual: owner,
                        cause,
                    });
                for (&coord, bound) in restored.owners.maps.values_mut().flatten() {
                    if coords.binary_search(&coord).is_ok() {
                        *bound = owner;
                    }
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
        if let Some(owners) = installed.maps.get(&id) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_headroom_includes_follow_up_owner_publications() {
        let coord = NavTileCoord::default();
        assert!(check_headroom(u64::MAX - 3, 2, 1, coord).is_ok());
        assert!(
            matches!(check_headroom(u64::MAX - 2, 2, 1, coord), Err(NavTileError::GenerationExhausted(c)) if c == coord)
        );
    }
}
