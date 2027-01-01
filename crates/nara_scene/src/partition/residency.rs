//! Absolute cell coverage for consumers that follow the partition's lifetime.
use super::{
    SceneManager, WorldPartitionState,
    index::{BoundsNode, regular_bounds},
};
use crate::{SceneActivationKey, WorldPartitionBounds3d, WorldPartitionCell};

/// Multiple spatial cells can share one immutable region owner and activation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PartitionCellResidency {
    pub cell: WorldPartitionCell,
    pub bounds: WorldPartitionBounds3d,
    /// Only published visits are resident. Generation is monotonic within a scene manager.
    pub activation: Option<SceneActivationKey>,
    /// Volume demand or unfinished retirement can retain a cell without a Ready visit.
    pub pinned: bool,
}

/// A complete, deterministic view, including released cells. An absent cell conveys no
/// ownership. Consumers may retain the snapshot across updates without borrowing the ECS.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PartitionResidencySnapshot {
    cells: Vec<PartitionCellResidency>,
    root: Option<BoundsNode>,
    spatial_order: Vec<usize>,
}

#[derive(Clone, Copy, Debug, thiserror::Error, PartialEq, Eq)]
pub enum PartitionResidencyError {
    #[error("invalid partition cell dimensions")]
    InvalidCellSize,
    #[error("partition activation does not belong to the cell's scene")]
    InvalidActivation,
}

impl PartitionResidencySnapshot {
    /// Build from absolute world cells and the current visit and pin of each owner.
    pub fn from_cells(
        cell_size: f32,
        cells: impl IntoIterator<Item = (WorldPartitionCell, Option<SceneActivationKey>, bool)>,
    ) -> Result<Self, PartitionResidencyError> {
        let mut rows = Vec::new();
        for (cell, activation, pinned) in cells {
            if activation.is_some_and(|key| {
                (key.region.scene != cell.scene && Some(key.region.scene) != cell.hlod_scene)
                    || key.generation == 0
            }) {
                return Err(PartitionResidencyError::InvalidActivation);
            }
            let bounds = if let Some(bounds) = cell.bounds {
                bounds
            } else {
                if !cell_size.is_finite() || cell_size <= 0.0 {
                    return Err(PartitionResidencyError::InvalidCellSize);
                }
                let (min, max) = regular_bounds(cell.coord, cell_size.into());
                WorldPartitionBounds3d::new(min, max)
                    .ok_or(PartitionResidencyError::InvalidCellSize)?
            };
            rows.push(PartitionCellResidency {
                cell,
                bounds,
                activation,
                pinned,
            });
        }
        rows.sort_unstable_by_key(|row| {
            (
                row.cell.coord,
                row.cell.scene,
                row.cell.hlod_scene,
                row.cell.priority,
                row.cell.bounds.is_some(),
                row.bounds.min().map(f64::to_bits),
                row.bounds.max().map(f64::to_bits),
                row.activation,
                row.pinned,
            )
        });
        // Keep the canonical public order independent of BVH layout. Retain only row
        // indices, so many chunk queries can share the same absolute bounds.
        let mut indexed: Vec<_> = rows
            .iter()
            .enumerate()
            .map(|(i, row)| (row.bounds, i))
            .collect();
        let root = (!indexed.is_empty()).then(|| BoundsNode::build(&mut indexed, 0));
        let spatial_order = indexed.into_iter().map(|(_, i)| i).collect();
        Ok(Self {
            cells: rows,
            root,
            spatial_order,
        })
    }

    #[must_use]
    pub fn cells(&self) -> &[PartitionCellResidency] {
        &self.cells
    }

    /// True only for a footprint covered by at least one cell with every overlapping
    /// cell released. Shared faces do not count. Unmanaged footprints stay live.
    #[must_use]
    pub fn is_released(&self, bounds: WorldPartitionBounds3d) -> bool {
        let Some(root) = &self.root else { return false };
        let (min, max) = (bounds.min(), bounds.max());
        let mut covered = false;
        let retained = root.any_overlapping_leaf(min, max, &mut |range| {
            self.spatial_order[range].iter().any(|&index| {
                let row = &self.cells[index];
                if (0..3).all(|i| min[i].max(row.bounds.min()[i]) < max[i].min(row.bounds.max()[i]))
                {
                    covered = true;
                    row.activation.is_some() || row.pinned
                } else {
                    false
                }
            })
        });
        covered && !retained
    }

    pub fn resident_cells(&self) -> impl Iterator<Item = &PartitionCellResidency> {
        self.cells.iter().filter(|row| row.activation.is_some())
    }

    pub fn pinned_cells(&self) -> impl Iterator<Item = &PartitionCellResidency> {
        self.cells.iter().filter(|row| row.pinned)
    }
}

impl WorldPartitionState {
    /// Current activation attempts with immutable owner coordinates and layer identity.
    /// Preloads without an instance are counted separately by pending_chunks.
    pub fn streaming_visits<'a>(
        &'a self,
        manager: &'a SceneManager,
    ) -> impl Iterator<Item = (SceneActivationKey, bool, bool)> + 'a {
        self.resident_regions().filter_map(|(region, instance)| {
            let key = SceneActivationKey::new(region, instance, manager.generation(instance)?);
            Some((
                key,
                manager.ready_region_activation(instance) == Some(key),
                self.index.proxy_children.contains_key(&region.scene),
            ))
        })
    }

    pub fn pending_chunks(&self, manager: &SceneManager) -> usize {
        self.demand
            .desired
            .keys()
            .filter(|&&region| {
                self.instance_for_region(region)
                    .and_then(|id| manager.ready_region_activation(id))
                    .is_none()
            })
            .count()
    }

    /// Absolute bounds of a layer's owning cell, including authored grid overrides.
    pub fn streaming_bounds(&self, scene: nara_core::AssetId) -> Option<WorldPartitionBounds3d> {
        let (size, cells) = self.index.geometry();
        let cell = &cells[*self.index.scene_rows.get(&scene)?];
        cell.bounds.or_else(|| {
            let (min, max) = regular_bounds(cell.coord, size.into());
            WorldPartitionBounds3d::new(min, max)
        })
    }

    /// Sample after streaming updates, using the effective grid (including authored overrides).
    pub fn residency_snapshot(
        &self,
        manager: &SceneManager,
    ) -> Result<PartitionResidencySnapshot, PartitionResidencyError> {
        let (size, cells) = self.index.geometry();
        let ready: std::collections::BTreeMap<_, _> = manager
            .ready_region_activations()
            .map(|key| (key.region, key))
            .collect();
        PartitionResidencySnapshot::from_cells(
            size,
            cells.iter().map(|&cell| {
                let region = self.index.owner(cell.scene);
                let proxy = cell.hlod_scene.map(|scene| self.index.owner(scene));
                let activation = ready.get(&region).or_else(|| ready.get(&proxy?)).copied();
                let pinned = proxy.is_some_and(|r| {
                    manager.is_region_retiring(r)
                        || self.demand.desired.get(&r).is_some_and(|d| d.pinned)
                }) || manager.is_region_retiring(region)
                    || self
                        .demand
                        .desired
                        .get(&region)
                        .is_some_and(|demand| demand.pinned);
                (cell, activation, pinned)
            }),
        )
    }
}
