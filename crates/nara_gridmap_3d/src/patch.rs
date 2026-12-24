use crate::{GridCellCoord, GridCellValue, GridChunkCoord, GridFace, GridMap3d, GridMap3dError};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridCellDelta {
    pub coord: GridCellCoord,
    pub before: Option<GridCellValue>,
    pub after: Option<GridCellValue>,
}

/// Optimistic edits against a snapshot. Repeated writes keep the first precondition
/// and the final value. Apply validates the entire patch before committing any edit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GridMap3dPatch(BTreeMap<GridCellCoord, GridCellDelta>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridMap3dPatchReceipt {
    pub dirty_chunks: Vec<GridChunkCoord>,
    pub changed_cells: usize,
    pub inverse: GridMap3dPatch,
}

impl GridMap3dPatch {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn deltas(&self) -> impl ExactSizeIterator<Item = &GridCellDelta> {
        self.0.values()
    }
    fn edit(
        &mut self,
        map: &GridMap3d,
        coord: GridCellCoord,
        after: Option<GridCellValue>,
    ) -> &mut Self {
        let before = self
            .0
            .get(&coord)
            .map_or_else(|| map.cell(coord), |d| d.before);
        if before == after {
            self.0.remove(&coord);
        } else {
            self.0.insert(
                coord,
                GridCellDelta {
                    coord,
                    before,
                    after,
                },
            );
        }
        self
    }
    pub fn set_cell(
        &mut self,
        map: &GridMap3d,
        p: GridCellCoord,
        value: GridCellValue,
    ) -> &mut Self {
        self.edit(map, p, Some(value))
    }
    pub fn clear_cell(&mut self, map: &GridMap3d, p: GridCellCoord) -> &mut Self {
        self.edit(map, p, None)
    }
    /// Inclusive bounds. An inverted axis gives an empty box.
    pub fn fill_box(
        &mut self,
        map: &GridMap3d,
        min: GridCellCoord,
        max: GridCellCoord,
        value: GridCellValue,
    ) -> &mut Self {
        for p in min.through(max) {
            self.set_cell(map, p, value);
        }
        self
    }
    // Newly painted cells are absent from the map. Snapshot just those keys so
    // clearing or relabeling a sparse region never scans the volume of empty space.
    fn additions(&self, min: GridCellCoord, max: GridCellCoord) -> Vec<GridCellCoord> {
        self.0
            .range(min..=max.max(min))
            .filter(|(p, d)| d.before.is_none() && p.inside(min, max))
            .map(|(&p, _)| p)
            .collect()
    }
    pub fn clear_box(
        &mut self,
        map: &GridMap3d,
        min: GridCellCoord,
        max: GridCellCoord,
    ) -> &mut Self {
        for p in map.cells_in_box(min, max).chain(self.additions(min, max)) {
            self.clear_cell(map, p);
        }
        self
    }
    /// Relabel occupied cells, including earlier writes in this patch.
    pub fn paint_layer(
        &mut self,
        map: &GridMap3d,
        min: GridCellCoord,
        max: GridCellCoord,
        layer: u8,
    ) -> &mut Self {
        for p in map.cells_in_box(min, max).chain(self.additions(min, max)) {
            if let Some(mut value) = self.0.get(&p).map_or_else(|| map.cell(p), |d| d.after) {
                value.layer = layer;
                self.set_cell(map, p, value);
            }
        }
        self
    }
    pub fn apply(&self, map: &mut GridMap3d) -> Result<GridMap3dPatchReceipt, GridMap3dError> {
        let mut dirty = BTreeSet::new();
        let mut inverse = Self::new();
        for &GridCellDelta {
            coord,
            before,
            after,
        } in self.deltas()
        {
            if map.cell(coord) != before {
                return Err(GridMap3dError::Conflict(coord));
            }
            if let Some(value) = after
                && map.palette().get(value.palette_id).is_none()
            {
                return Err(GridMap3dError::UnknownEntry(value.palette_id));
            }
            dirty.insert(coord.chunk_coord(map.chunk_size()));
            let occlusion = |value: Option<GridCellValue>| {
                value
                    .and_then(|v| map.palette().get(v.palette_id))
                    .filter(|e| e.occluder())
                    .map(|e| e.solid_collider)
            };
            if occlusion(before) != occlusion(after) {
                for face in GridFace::ALL {
                    if let Some(q) = coord.neighbor(face)
                        && map.entry_at(q).is_some_and(|e| e.occluder())
                    {
                        dirty.insert(q.chunk_coord(map.chunk_size()));
                    }
                }
            }
            inverse.0.insert(
                coord,
                GridCellDelta {
                    coord,
                    before: after,
                    after: before,
                },
            );
        }
        if dirty.iter().any(|&c| map.chunk_revision(c) == u64::MAX) {
            return Err(GridMap3dError::RevisionOverflow);
        }
        for delta in self.deltas() {
            map.write(delta.coord, delta.after);
        }
        for &chunk in &dirty {
            map.bump(chunk);
        }
        Ok(GridMap3dPatchReceipt {
            dirty_chunks: dirty.into_iter().collect(),
            changed_cells: self.0.len(),
            inverse,
        })
    }
}
