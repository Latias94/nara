use std::collections::{BTreeMap, HashSet};

use glam::{DVec2, DVec3, Vec3Swizzles};
use nara_core::{Affine3A, Vec3};
use nara_ecs::Entity;
use rstar::{
    RTree, RTreeObject,
    primitives::{GeomWithData, Rectangle},
};

use crate::NavObstacle3d;

use super::{NavMeshTile3d, NavTileBounds, NavTileConfig, TiledNavMesh3d, shape::WorldShape};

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
        extent.is_finite().then_some(extent)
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
    pub(super) fn translate_origin(&mut self, delta: DVec3) {
        let center = (Vec3::from(self.world_transform.translation).as_dvec3() + delta).as_vec3();
        self.world_transform.translation = center.into();
        if let Some(extent) = self.shape.world_extent(self.world_transform) {
            let extent = extent + Vec3::splat(self.padding);
            self.min = center - extent;
            self.max = center + extent;
        }
    }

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

    pub(super) fn xz_bounds(self) -> NavTileBounds {
        NavTileBounds {
            min: self.min.xz(),
            max: self.max.xz(),
        }
    }

    fn same_shape_and_pose(self, other: Self, epsilon: f32) -> bool {
        if self.shape != other.shape || self.padding != other.padding {
            return false;
        }
        let delta = Affine3A {
            matrix3: self.world_transform.matrix3 - other.world_transform.matrix3,
            translation: self.world_transform.translation - other.world_transform.translation,
        };
        self.shape.world_extent(delta).is_some_and(|extent| {
            (extent + Vec3::from(delta.translation).abs())
                .as_dvec3()
                .length()
                <= f64::from(epsilon)
        })
    }
}

#[derive(Debug, Default)]
pub(super) struct ObstacleTracking {
    active: BTreeMap<Entity, (NavTileObstacle, u64)>,
    index: RTree<GeomWithData<Rectangle<[f64; 2]>, Entity>>,
    revision: u64,
}

impl ObstacleTracking {
    pub(super) fn translate_origin(&mut self, delta: DVec3) {
        for (obstacle, _) in self.active.values_mut() {
            obstacle.translate_origin(delta);
        }
        self.index = RTree::bulk_load(
            self.active
                .values()
                .map(|&(obstacle, _)| indexed(obstacle))
                .collect(),
        );
    }

    fn update(
        &mut self,
        config: NavTileConfig,
        epsilon: f32,
        obstacles: impl Iterator<Item = NavTileObstacle>,
    ) -> Vec<NavTileBounds> {
        let mut changes = Vec::new();
        let revision = self.revision + 1;
        let mut previous = std::mem::take(&mut self.active);
        for current in obstacles.filter(|obstacle| obstacle.carve) {
            let rect = current.xz_bounds();
            if let Some((old, old_revision)) = previous.remove(&current.entity) {
                let old_rect = old.xz_bounds();
                if old.same_shape_and_pose(current, epsilon)
                    && overlap(config, old_rect) == overlap(config, rect)
                {
                    self.active.insert(current.entity, (old, old_revision));
                    continue;
                }
                self.index.remove(&indexed(old));
                changes.push(old_rect);
            }
            self.index.insert(indexed(current));
            changes.push(rect);
            self.active.insert(current.entity, (current, revision));
        }
        for (obstacle, _) in previous.into_values() {
            self.index.remove(&indexed(obstacle));
            changes.push(obstacle.xz_bounds());
        }
        if !changes.is_empty() {
            self.revision = revision;
        }
        changes
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn intersecting(
        &self,
        bounds: NavTileBounds,
    ) -> impl Iterator<Item = NavTileObstacle> + '_ {
        self.intersecting_since(bounds, 0)
    }

    fn intersecting_since(
        &self,
        bounds: NavTileBounds,
        revision: u64,
    ) -> impl Iterator<Item = NavTileObstacle> + '_ {
        self.index
            .locate_in_envelope_intersecting(rectangle(bounds).envelope())
            .filter_map(move |entry| {
                let (obstacle, updated) = self.active[&entry.data];
                (updated > revision).then_some(obstacle)
            })
    }
}

impl TiledNavMesh3d {
    pub(super) fn track_obstacles(
        &mut self,
        epsilon: f32,
        obstacles: impl Iterator<Item = NavTileObstacle>,
    ) {
        let mut touched = BTreeMap::new();
        for rect in self.obstacles.update(self.config, epsilon, obstacles) {
            let Some(range) = overlap(self.config, rect) else {
                continue;
            };
            for &[x, z] in self.coverage.locate_in_envelope(range.envelope()) {
                let coord = super::NavTileCoord::new(x as i32, z as i32);
                touched
                    .entry(coord)
                    .and_modify(|old: &mut NavTileBounds| {
                        old.min = old.min.min(rect.min);
                        old.max = old.max.max(rect.max);
                    })
                    .or_insert(rect);
            }
        }
        for (coord, rect) in touched {
            let _ = self.queue_tile(coord, Some(rect));
            if let Some((bounds, tile)) = self.config.tile_bounds(coord).zip(self.tiles.get(&coord))
            {
                let covered = self.obstacle_cover(bounds, tile);
                if covered != tile.blocked {
                    self.tiles.get_mut(&coord).unwrap().blocked = covered;
                    self.record_surface_change(coord);
                }
            }
        }
    }

    /// Mask faces touched by newer obstacle poses until a bake of those poses publishes.
    pub(super) fn obstacle_cover(
        &self,
        bounds: NavTileBounds,
        tile: &NavMeshTile3d,
    ) -> HashSet<u32> {
        let height = self
            .baker
            .as_ref()
            .map_or(0.0, |source| source.0.obstacle_clearance_height());
        let height = f64::from(height.max(0.0));
        let mut blocked = HashSet::new();
        for obstacle in self
            .obstacles
            .intersecting_since(bounds, tile.obstacle_revision)
        {
            let shape = WorldShape::new(obstacle);
            let min = obstacle.min.as_dvec3() - DVec3::Y * height;
            let max = obstacle.max.as_dvec3();
            for (face, points) in tile.mesh.surface_index().overlapping_faces(min, max) {
                if !blocked.contains(&face) && shape.intersects_clearance(points, height) {
                    blocked.insert(face);
                }
            }
        }
        blocked
    }
}

fn rectangle(bounds: NavTileBounds) -> Rectangle<[f64; 2]> {
    Rectangle::from_corners(
        bounds.min.as_dvec2().to_array(),
        bounds.max.as_dvec2().to_array(),
    )
}

fn indexed(obstacle: NavTileObstacle) -> GeomWithData<Rectangle<[f64; 2]>, Entity> {
    GeomWithData::new(rectangle(obstacle.xz_bounds()), obstacle.entity)
}

fn overlap(config: NavTileConfig, bounds: NavTileBounds) -> Option<super::grid::TileRange> {
    let border = DVec2::splat(f64::from(config.tile_border));
    config.overlapping(
        bounds.min.as_dvec2() - border,
        bounds.max.as_dvec2() + border,
    )
}
