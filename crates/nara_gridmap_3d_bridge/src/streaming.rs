//! Opt-in partition streaming for axis-aligned GridMap3d owners.
use std::collections::{BTreeMap, BTreeSet};

use nara_gridmap_3d::{GridChunkCoord, GridMap3d, GridMap3dError, UnloadedChunkGroups};
use nara_scene::partition::PartitionResidencySnapshot;

/// Keep one bridge with each map for as long as any of its chunks are detached.
/// The bridge owns the suspended payloads. Restore them with an empty snapshot before
/// removing the bridge or changing the epoch outside paired checkpoint restore.
#[derive(Clone, Default, Debug, nara_ecs::Component)]
pub struct GridMapPartitionResidencyBridge {
    pub(crate) detached: UnloadedChunkGroups,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct GridMapResidencyChanges {
    pub unloaded: BTreeSet<GridChunkCoord>,
    pub reloaded: BTreeSet<GridChunkCoord>,
    /// Released chunks retained by a piece extending into a live or unmanaged chunk.
    pub pinned: BTreeSet<GridChunkCoord>,
}

impl GridMapPartitionResidencyBridge {
    /// Clone the complete map for full-map serialization, leaving live residency intact.
    /// Fails if any unloaded destination is unowned or its generation has changed.
    pub fn materialize_complete_map(&self, map: &GridMap3d) -> Result<GridMap3d, GridMap3dError> {
        self.detached.materialize_complete_map(map)
    }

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
        let mut changes = GridMapResidencyChanges::default();
        let mut restore = BTreeSet::new();
        for (id, coords) in self.detached.groups() {
            for coord in coords.clone() {
                if !released(map, snapshot, origin, coord)? {
                    restore.insert(id);
                    changes.reloaded.extend(coords);
                    break;
                }
            }
        }
        let mut released_chunks = BTreeSet::new();
        for coord in map.occupied_chunks() {
            if released(map, snapshot, origin, coord)? {
                released_chunks.insert(coord);
            }
        }
        let mut unload = Vec::new();
        if !released_chunks.is_empty() {
            let mut links = BTreeMap::<_, BTreeSet<_>>::new();
            for (a, b) in map.piece_spans().chunk_links() {
                links.entry(a).or_default().insert(b);
                links.entry(b).or_default().insert(a);
            }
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
                changes.unloaded.extend(&group);
                unload.push(group.into_iter().collect());
            }
        }
        self.detached.sync(map, &unload, &restore)?;
        Ok(changes)
    }
}

fn released(
    map: &GridMap3d,
    snapshot: &PartitionResidencySnapshot,
    origin: [f64; 3],
    coord: GridChunkCoord,
) -> Result<bool, GridMap3dError> {
    let (mut min, mut max) = map.chunk_local_bounds_f64(coord)?;
    let overflow = || GridMap3dError::CoordinateOverflow;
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
