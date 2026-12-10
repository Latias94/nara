use std::collections::BTreeMap;

use glam::{DVec2, Vec3Swizzles};
use nara_core::{Affine3A, Vec3};
use nara_ecs::{Entity, Resource};

use crate::NavObstacle3d;

use super::{NavTileBounds, NavTileCoord, TiledNavMesh3d};

/// A centered local-space shape transformed by the entity's full world affine.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NavObstacleShape3d {
    Box { half_extents: Vec3 },
    Cylinder { radius: f32, half_height: f32 },
    Sphere { radius: f32 },
}

impl Default for NavObstacleShape3d {
    fn default() -> Self {
        Self::Cylinder {
            radius: 0.3,
            half_height: 0.875,
        }
    }
}

impl NavObstacleShape3d {
    fn world_extent(self, affine: Affine3A) -> Option<Vec3> {
        let support = |row: Vec3| match self {
            Self::Box { half_extents } if half_extents.cmpgt(Vec3::ZERO).all() => {
                row.abs().dot(half_extents)
            }
            Self::Cylinder {
                radius,
                half_height,
            } if radius > 0.0 && half_height > 0.0 => {
                row.xz().length() * radius + row.y.abs() * half_height
            }
            Self::Sphere { radius } if radius > 0.0 => row.length() * radius,
            _ => f32::NAN,
        };
        let extent = Vec3::from_array(std::array::from_fn(|axis| {
            support(affine.matrix3.row(axis).into())
        }));
        (extent.is_finite() && extent.cmpgt(Vec3::ZERO).all()).then_some(extent)
    }
}

/// An active obstacle captured for a bake. Bounds enclose the transformed shape and its padding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavTileObstacle {
    pub entity: Entity,
    pub shape: NavObstacleShape3d,
    pub world_transform: Affine3A,
    pub padding: f32,
    pub carve: bool,
    pub min: Vec3,
    pub max: Vec3,
}

impl NavTileObstacle {
    /// Captures an enabled, finite obstacle with a nondegenerate world transform.
    #[must_use]
    pub fn new(entity: Entity, obstacle: NavObstacle3d, world_transform: Affine3A) -> Option<Self> {
        let determinant = world_transform.matrix3.determinant();
        if !obstacle.enabled
            || !world_transform.is_finite()
            || !determinant.is_finite()
            || determinant == 0.0
            || !obstacle.padding.is_finite()
        {
            return None;
        }
        let padding = obstacle.padding.max(0.0);
        let extent = obstacle.shape.world_extent(world_transform)? + Vec3::splat(padding);
        let center = Vec3::from(world_transform.translation);
        let (min, max) = (center - extent, center + extent);
        (min.is_finite() && max.is_finite()).then_some(Self {
            entity,
            shape: obstacle.shape,
            world_transform,
            padding,
            carve: obstacle.carve,
            min,
            max,
        })
    }

    fn xz_bounds(self) -> NavTileBounds {
        NavTileBounds {
            min: self.min.xz(),
            max: self.max.xz(),
        }
    }

    fn same_shape_and_pose(self, other: Self, epsilon: f32) -> bool {
        self.shape == other.shape
            && self.carve == other.carve
            && self.padding == other.padding
            && self
                .world_transform
                .abs_diff_eq(other.world_transform, epsilon)
    }
}

/// Desired generations and the footprints of pending tile bakes. A pending tile keeps its FIFO
/// position across repeated edits. Prior and new obstacle rectangles are recorded independently.
#[derive(Debug, Default, Resource)]
pub struct DirtyNavTiles {
    desired: BTreeMap<NavTileCoord, u64>,
    pub(super) pending: BTreeMap<NavTileCoord, PendingTile>,
    next_sequence: u64,
}

#[derive(Debug)]
pub(super) struct PendingTile {
    pub(super) sequence: u64,
    footprints: Vec<NavTileBounds>,
}

impl DirtyNavTiles {
    /// Requests a tile bake or supersedes one already pending or running.
    pub fn mark_dirty(&mut self, coord: NavTileCoord) -> u64 {
        self.mark(coord, 0, &[])
    }

    #[must_use]
    pub fn desired_generation(&self, coord: NavTileCoord) -> Option<u64> {
        self.desired.get(&coord).copied()
    }

    #[must_use]
    pub fn footprint(&self, coord: NavTileCoord) -> &[NavTileBounds] {
        self.pending
            .get(&coord)
            .map_or(&[], |entry| &entry.footprints)
    }

    #[must_use]
    pub fn queued(&self) -> usize {
        self.pending.len()
    }

    pub(super) fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    pub(super) fn dispatch(
        &mut self,
        coord: NavTileCoord,
        published: u64,
    ) -> (u64, Vec<NavTileBounds>) {
        let footprints = self
            .pending
            .remove(&coord)
            .map_or_else(Vec::new, |entry| entry.footprints);
        let desired = self.desired.entry(coord).or_default();
        *desired = (*desired).max(published.saturating_add(1));
        (*desired, footprints)
    }

    pub(super) fn retry(
        &mut self,
        coord: NavTileCoord,
        generation: u64,
        footprints: Vec<NavTileBounds>,
    ) {
        if self.desired_generation(coord) != Some(generation) || self.pending.contains_key(&coord) {
            return;
        }
        let sequence = self.next_sequence;
        self.next_sequence = sequence.saturating_add(1);
        self.pending.insert(
            coord,
            PendingTile {
                sequence,
                footprints,
            },
        );
    }

    fn mark(&mut self, coord: NavTileCoord, published: u64, footprints: &[NavTileBounds]) -> u64 {
        let desired = self.desired.entry(coord).or_default();
        *desired = (*desired).max(published).saturating_add(1);
        let pending = self.pending.entry(coord).or_insert_with(|| {
            let sequence = self.next_sequence;
            self.next_sequence = sequence.saturating_add(1);
            PendingTile {
                sequence,
                footprints: Vec::new(),
            }
        });
        for &rect in footprints {
            if !pending.footprints.contains(&rect) {
                pending.footprints.push(rect);
            }
        }
        *desired
    }
}

#[derive(Default)]
pub(super) struct ObstacleTracking {
    pub(super) active: BTreeMap<Entity, NavTileObstacle>,
    previous: BTreeMap<Entity, NavTileObstacle>,
}

impl ObstacleTracking {
    pub(super) fn update(
        &mut self,
        grid: &TiledNavMesh3d,
        dirty: &mut DirtyNavTiles,
        epsilon: f32,
        obstacles: impl Iterator<Item = NavTileObstacle>,
    ) {
        std::mem::swap(&mut self.active, &mut self.previous);
        self.active
            .extend(obstacles.map(|obstacle| (obstacle.entity, obstacle)));
        for (&entity, current) in &mut self.active {
            let previous = self.previous.remove(&entity);
            if let Some(previous) = previous
                && previous.same_shape_and_pose(*current, epsilon)
                && overlap(grid, previous.xz_bounds()) == overlap(grid, current.xz_bounds())
            {
                // Compare against the last accepted pose so small movements can accumulate.
                *current = previous;
            } else {
                mark_union(grid, dirty, previous, Some(*current));
            }
        }
        for (_, previous) in std::mem::take(&mut self.previous) {
            mark_union(grid, dirty, Some(previous), None);
        }
    }
}

fn overlap(grid: &TiledNavMesh3d, bounds: NavTileBounds) -> Option<super::grid::TileRange> {
    let border = DVec2::splat(f64::from(grid.config.tile_border));
    grid.config.overlapping(
        bounds.min.as_dvec2() - border,
        bounds.max.as_dvec2() + border,
    )
}

fn mark_union(
    grid: &TiledNavMesh3d,
    dirty: &mut DirtyNavTiles,
    previous: Option<NavTileObstacle>,
    current: Option<NavTileObstacle>,
) {
    let previous = previous
        .map(NavTileObstacle::xz_bounds)
        .and_then(|rect| Some((rect, overlap(grid, rect)?)));
    let current = current
        .map(NavTileObstacle::xz_bounds)
        .and_then(|rect| Some((rect, overlap(grid, rect)?)));
    if let Some((rect, range)) = previous {
        for coord in range
            .iter()
            .filter(|&coord| current.is_none_or(|(_, next)| !next.contains(coord)))
        {
            dirty.mark(coord, grid.revision_at(coord), &[rect]);
        }
    }
    if let Some((rect, range)) = current {
        for coord in range.iter() {
            let published = grid.revision_at(coord);
            if let Some((old_rect, _)) = previous.filter(|(_, old)| old.contains(coord)) {
                dirty.mark(coord, published, &[old_rect, rect]);
            } else {
                dirty.mark(coord, published, &[rect]);
            }
        }
    }
}
