//! Opt-in partition streaming for axis-aligned GridMap3d owners.
use std::collections::{BTreeMap, BTreeSet};

use nara_gridmap_3d::{
    CHUNK_SIZE, CHUNK_VOLUME, ChunkResidency, GridChunkCoord, GridMap3d, GridMap3dError, HexFace,
    UnloadedChunks,
};
use nara_scene::partition::PartitionResidencySnapshot;

/// Keep one bridge with each map for as long as any of its chunks are detached.
/// The bridge owns the suspended payloads. Restore them with an empty snapshot before
/// removing the bridge or changing the map's rollback epoch.
#[derive(Default, Debug, nara_ecs::Component)]
pub struct GridMapPartitionResidencyBridge {
    detached: BTreeMap<GridChunkCoord, Detached>,
}

#[derive(Debug)]
struct Detached {
    epoch: (u64, u64),
    generations: Vec<(GridChunkCoord, u64)>,
    payload: UnloadedChunks,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct GridMapResidencyChanges {
    pub unloaded: BTreeSet<GridChunkCoord>,
    pub reloaded: BTreeSet<GridChunkCoord>,
    /// Released chunks retained by a piece extending into a live or unmanaged chunk.
    pub pinned: BTreeSet<GridChunkCoord>,
}

impl GridMapPartitionResidencyBridge {
    /// Synchronize before the existing fixed-step and render adapters run. Pass the
    /// absolute map origin (independent of floating-origin shifts), in world units.
    /// Only occupied chunks overlapping authored cells are managed. Any resident or
    /// explicitly pinned overlap keeps the entire connected piece group loaded.
    pub fn sync(
        &mut self,
        map: &mut GridMap3d,
        snapshot: &PartitionResidencySnapshot,
        origin: [f64; 3],
    ) -> Result<GridMapResidencyChanges, GridMap3dError> {
        if !origin.into_iter().all(f64::is_finite) {
            return Err(GridMap3dError::CoordinateOverflow);
        }
        let epoch = map.publication_epoch();
        let mut restore = Vec::new();
        for (&id, group) in &self.detached {
            if group.epoch != epoch {
                return Err(GridMap3dError::StalePatch);
            }
            let mut needed = false;
            for &(coord, generation) in &group.generations {
                let stamp = map.ledger().stamp(coord);
                if stamp.residency != ChunkResidency::Unloaded || stamp.residency_gen != generation
                {
                    return Err(GridMap3dError::StalePatch);
                }
                needed |= !released(map, snapshot, origin, coord)?;
            }
            if needed {
                restore.push(id);
            }
        }
        let mut released_chunks = BTreeSet::new();
        for coord in map.occupied_chunks() {
            if released(map, snapshot, origin, coord)? {
                released_chunks.insert(coord);
            }
        }
        let mut changes = GridMapResidencyChanges::default();
        if !released_chunks.is_empty() {
            let mut links = piece_links(map)?;
            while let Some(start) = released_chunks.pop_first() {
                let mut group = BTreeSet::from([start]);
                let mut stack = vec![start];
                let mut pinned = false;
                while let Some(coord) = stack.pop() {
                    for neighbor in links.remove(&coord).into_iter().flatten() {
                        if group.insert(neighbor) {
                            pinned |= !released_chunks.remove(&neighbor);
                            stack.push(neighbor);
                        }
                    }
                }
                if pinned {
                    for coord in group {
                        if released(map, snapshot, origin, coord)? {
                            changes.pinned.insert(coord);
                        }
                    }
                    continue;
                }
                let coords: Vec<_> = group.into_iter().collect();
                // Reserve room for both transitions before giving up the live payload.
                for &coord in &coords {
                    let stamp = map.ledger().stamp(coord);
                    if stamp.revision.checked_add(2).is_none()
                        || stamp.residency_gen.checked_add(2).is_none()
                    {
                        return Err(GridMap3dError::RevisionOverflow);
                    }
                }
                // GridMap validates the complete PieceSpanIndex before changing any chunk.
                let payload = map.unload_chunks(&coords)?;
                changes.unloaded.extend(&coords);
                let generations = coords
                    .into_iter()
                    .map(|c| (c, map.ledger().stamp(c).residency_gen))
                    .collect();
                self.detached.insert(
                    start,
                    Detached {
                        epoch,
                        generations,
                        payload,
                    },
                );
            }
        }
        for id in restore {
            let group = self
                .detached
                .remove(&id)
                .ok_or(GridMap3dError::StalePatch)?;
            map.reload_chunks(group.payload)?;
            changes
                .reloaded
                .extend(group.generations.into_iter().map(|(coord, _)| coord));
        }
        Ok(changes)
    }
}

// The public span index exposes counts. Follower offsets give the actual edges,
// including the reverse links needed when the anchor's partition releases first.
fn piece_links(
    map: &GridMap3d,
) -> Result<BTreeMap<GridChunkCoord, BTreeSet<GridChunkCoord>>, GridMap3dError> {
    let mut links = BTreeMap::<_, BTreeSet<_>>::new();
    for (cell, value) in map.cells() {
        if value.offset().is_none() {
            continue;
        }
        let (anchor, _) = map
            .anchor_at(cell)
            .ok_or(GridMap3dError::InvalidPiece(cell))?;
        let (a, b) = (cell.chunk_coord(), anchor.chunk_coord());
        if a != b {
            links.entry(a).or_default().insert(b);
            links.entry(b).or_default().insert(a);
        }
    }
    Ok(links)
}

fn released(
    map: &GridMap3d,
    snapshot: &PartitionResidencySnapshot,
    origin: [f64; 3],
    coord: GridChunkCoord,
) -> Result<bool, GridMap3dError> {
    let size = map.cell_size();
    let topology = map.topology();
    let overflow = || GridMap3dError::CoordinateOverflow;
    let first = coord.origin().ok_or_else(overflow)?;
    let mut min = topology.local_origin(first, size).ok_or_else(overflow)?;
    let mut max = min;
    if topology.is_hex() {
        // Axial coordinates project monotonically onto both horizontal axes.
        let last = coord.cell(CHUNK_VOLUME - 1).ok_or_else(overflow)?;
        for corner in topology
            .hex_corners(first, size, HexFace::NegY)
            .ok_or_else(overflow)?
        {
            for axis in 0..3 {
                min[axis] = min[axis].min(corner[axis]);
            }
        }
        for corner in topology
            .hex_corners(last, size, HexFace::PosY)
            .ok_or_else(overflow)?
        {
            for axis in 0..3 {
                max[axis] = max[axis].max(corner[axis]);
            }
        }
    } else {
        for axis in 0..3 {
            max[axis] += f64::from(CHUNK_SIZE) * f64::from(size[axis]);
        }
    }
    for axis in 0..3 {
        min[axis] += origin[axis];
        max[axis] += origin[axis];
        if !min[axis].is_finite() || !max[axis].is_finite() || min[axis] >= max[axis] {
            return Err(overflow());
        }
    }
    let bounds = nara_scene::WorldPartitionBounds3d::new(min, max).ok_or_else(overflow)?;
    Ok(snapshot.is_released(bounds))
}
