use std::collections::BTreeMap;

use glam::{DVec3, Vec3Swizzles};
use nara_core::{Affine3A, Vec3};
use nara_ecs::Entity;
use rstar::{
    RTree, RTreeObject,
    primitives::{GeomWithData, Rectangle},
};

use crate::NavObstacle3d;

use super::{NavTileConfig, TiledNavMesh3d, grid::SourceBounds, shape::WorldShape};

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
    #[cfg(feature = "rollback")]
    pub(crate) fn write_digest(
        self,
        digest: &mut nara_input::replay::CanonicalDigest,
    ) -> crate::rollback::DigestResult {
        match self {
            Self::Box { half_extents } => {
                digest.push_u8(0);
                digest.push_vec3(half_extents)
            }
            Self::Cylinder {
                radius,
                half_height,
            } => {
                digest.push_u8(1);
                digest.push_f32(radius)?;
                digest.push_f32(half_height)
            }
            Self::Sphere { radius } => {
                digest.push_u8(2);
                digest.push_f32(radius)
            }
        }
    }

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
    /// Captures an enabled, finite obstacle with a nondegenerate world transform.
    #[must_use]
    pub fn new(entity: Entity, obstacle: NavObstacle3d, world_transform: Affine3A) -> Option<Self> {
        let center = Vec3::from(world_transform.translation).as_dvec3();
        SourceObstacle::new(entity, obstacle, world_transform, center)?.snapshot()
    }

    /// Prepares repeated intersection tests with axis-aligned boxes in the obstacle's world basis.
    /// The returned function takes the lower and upper corners and includes contact and padding.
    pub fn box_intersector(self) -> impl Fn(DVec3, DVec3) -> bool {
        let shape = WorldShape::new(self);
        move |min, max| shape.intersects_box(min, max)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct SourceObstacle {
    pub(super) entity: Entity,
    obstacle: NavObstacle3d,
    affine: Affine3A,
    center: DVec3,
    extent: DVec3,
}

impl SourceObstacle {
    pub(super) fn new(
        entity: Entity,
        mut obstacle: NavObstacle3d,
        affine: Affine3A,
        center: DVec3,
    ) -> Option<Self> {
        let determinant = affine.matrix3.determinant();
        if !obstacle.enabled
            || !affine.is_finite()
            || !center.is_finite()
            || !determinant.is_finite()
            || determinant == 0.0
            || !obstacle.padding.is_finite()
        {
            return None;
        }
        obstacle.padding = obstacle.padding.max(0.0);
        let extent = obstacle.shape.world_extent(affine)? + Vec3::splat(obstacle.padding);
        extent.is_finite().then_some(Self {
            entity,
            obstacle,
            affine,
            center,
            extent: extent.as_dvec3(),
        })
    }

    pub(super) fn snapshot(self) -> Option<NavTileObstacle> {
        let (min, max) = (
            Vec3::from_array(
                (self.center - self.extent)
                    .to_array()
                    .map(super::grid::lower),
            ),
            Vec3::from_array(
                (self.center + self.extent)
                    .to_array()
                    .map(super::grid::upper),
            ),
        );
        let world_transform = Affine3A {
            translation: self.center.as_vec3().into(),
            ..self.affine
        };
        let obstacle = self.obstacle;
        (min.is_finite() && max.is_finite()).then_some(NavTileObstacle {
            entity: self.entity,
            shape: obstacle.shape,
            world_transform,
            padding: obstacle.padding,
            carve: obstacle.carve,
            min,
            max,
        })
    }

    pub(super) fn bounds(self) -> SourceBounds {
        SourceBounds {
            min: (self.center - self.extent).xz(),
            max: (self.center + self.extent).xz(),
        }
    }

    fn same_shape_and_pose(self, other: Self, epsilon: f32) -> bool {
        if self.obstacle.shape != other.obstacle.shape
            || self.obstacle.padding != other.obstacle.padding
        {
            return false;
        }
        let delta = Affine3A {
            matrix3: self.affine.matrix3 - other.affine.matrix3,
            ..Affine3A::IDENTITY
        };
        self.obstacle
            .shape
            .world_extent(delta)
            .is_some_and(|extent| {
                (extent.as_dvec3() + (self.center - other.center).abs()).length()
                    <= f64::from(epsilon)
            })
    }
}

#[derive(Clone, Copy, Debug)]
struct TrackedObstacle {
    obstacle: SourceObstacle,
    order: nara_scene::EntityOrderKey,
    revision: u64,
    seen: bool,
}

#[derive(Debug, Default)]
#[cfg_attr(feature = "rollback", derive(Clone))]
pub(super) struct ObstacleTracking {
    active: BTreeMap<Entity, TrackedObstacle>,
    seen_generation: bool,
    index: RTree<GeomWithData<Rectangle<[f64; 2]>, Entity>>,
    revision: u64,
}

impl ObstacleTracking {
    #[cfg(feature = "rollback")]
    pub(super) fn write_digest(
        &self,
        digest: &mut nara_input::replay::CanonicalDigest,
        ordinal: &impl Fn(Entity) -> Option<u64>,
    ) -> crate::rollback::DigestResult {
        use crate::rollback::dvec3;

        digest.push_u64(self.revision);
        let mut rows: Vec<_> = self
            .active
            .iter()
            .filter_map(|(&entity, row)| Some((ordinal(entity)?, row)))
            .collect();
        rows.sort_unstable_by_key(|row| row.0);
        digest.push_u64(rows.len() as u64);
        for (ordinal, entry) in rows {
            let obstacle = entry.obstacle;
            digest.push_u64(ordinal);
            digest.push_u64(entry.revision);
            obstacle.obstacle.write_checkpoint_digest(digest)?;
            for coordinate in obstacle.affine.to_cols_array() {
                digest.push_f32(coordinate)?;
            }
            dvec3(digest, obstacle.center)?;
            dvec3(digest, obstacle.extent)?;
        }
        Ok(())
    }

    #[cfg(feature = "rollback")]
    pub(crate) fn rebind_order(&mut self, world: &nara_ecs::World) {
        let mut entries: Vec<_> = self
            .active
            .iter_mut()
            .map(|(&entity, entry)| {
                entry.order = nara_scene::EntityOrderKey::new(
                    entity,
                    world.get::<nara_scene::EntityIdentity>(entity),
                );
                (entry.order, entry.obstacle)
            })
            .collect();
        entries.sort_unstable_by_key(|&(order, obstacle)| (order, obstacle.entity));
        self.index = RTree::new();
        for (_, obstacle) in entries {
            self.index.insert(indexed(obstacle));
        }
    }

    fn update(
        &mut self,
        config: NavTileConfig,
        epsilon: f32,
        obstacles: impl Iterator<Item = (nara_scene::EntityOrderKey, SourceObstacle)>,
    ) -> Vec<SourceBounds> {
        let mut changes = Vec::new();
        let revision = self.revision + 1;
        // Every retained entry was seen last pass, so one generation bit suffices.
        self.seen_generation = !self.seen_generation;
        for (order, current) in obstacles.filter(|(_, obstacle)| obstacle.obstacle.carve) {
            let rect = current.bounds();
            if let Some(entry) = self.active.get_mut(&current.entity) {
                let old_rect = entry.obstacle.bounds();
                if entry.obstacle.same_shape_and_pose(current, epsilon)
                    && overlap(config, old_rect) == overlap(config, rect)
                {
                    entry.seen = self.seen_generation;
                    entry.order = order;
                    continue;
                }
                self.index.remove(&indexed(entry.obstacle));
                changes.push(old_rect);
            }
            self.index.insert(indexed(current));
            changes.push(rect);
            self.active.insert(
                current.entity,
                TrackedObstacle {
                    obstacle: current,
                    order,
                    revision,
                    seen: self.seen_generation,
                },
            );
        }
        let mut removed = Vec::new();
        self.active.retain(|_, entry| {
            if entry.seen == self.seen_generation {
                return true;
            }
            removed.push((entry.order, entry.obstacle));
            false
        });
        if !removed.is_empty() {
            removed.sort_unstable_by_key(|&(order, obstacle)| (order, obstacle.entity));
            for (_, obstacle) in removed {
                self.index.remove(&indexed(obstacle));
                changes.push(obstacle.bounds());
            }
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
        bounds: SourceBounds,
    ) -> impl Iterator<Item = SourceObstacle> + '_ {
        self.index
            .locate_in_envelope_intersecting(rectangle(bounds).envelope())
            .map(|entry| self.active[&entry.data].obstacle)
    }
}

impl TiledNavMesh3d {
    #[cfg(feature = "rollback")]
    pub(crate) fn rebind_obstacle_order(&mut self, world: &nara_ecs::World) {
        self.obstacles.rebind_order(world);
    }

    pub(crate) fn obstacle_is_baked(&self, entity: Entity) -> bool {
        let Some(entry) = self.obstacles.active.get(&entity) else {
            return false;
        };
        let Some(range) = overlap(self.bake_config(), entry.obstacle.bounds()) else {
            return false;
        };
        self.baker.is_some()
            && self
                .coverage
                .locate_in_envelope(range.envelope())
                .all(|&[x, z]| {
                    self.tile(super::NavTileCoord::new(x as i32, z as i32))
                        .is_none_or(|t| t.obstacle_revision >= entry.revision)
                })
    }
    // A wider halo can expose already settled obstacles to additional tiles.
    pub(super) fn expand_obstacle_coverage(&mut self, union: NavTileConfig) {
        if self.obstacles.active.is_empty() {
            return;
        }
        self.obstacles.revision += 1;
        let changes = self
            .obstacles
            .active
            .values_mut()
            .map(|entry| {
                entry.revision = self.obstacles.revision;
                entry.obstacle.bounds()
            })
            .collect();
        self.queue_obstacle_changes(changes, union);
    }
    pub(super) fn track_obstacles(
        &mut self,
        epsilon: f32,
        obstacles: impl Iterator<Item = (nara_scene::EntityOrderKey, SourceObstacle)>,
    ) {
        let changes = self
            .obstacles
            .update(self.bake_config(), epsilon, obstacles);
        self.queue_obstacle_changes(changes, self.bake_config());
    }
    fn queue_obstacle_changes(&mut self, changes: Vec<SourceBounds>, frame: NavTileConfig) {
        let mut touched = BTreeMap::new();
        for rect in changes {
            let Some(range) = overlap(frame, rect) else {
                continue;
            };
            for &[x, z] in self.coverage.locate_in_envelope(range.envelope()) {
                let coord = super::NavTileCoord::new(x as i32, z as i32);
                touched
                    .entry(coord)
                    .and_modify(|old: &mut SourceBounds| *old = old.union(rect))
                    .or_insert(rect);
            }
        }
        for (coord, rect) in touched {
            let _ = self.queue_tile(coord, Some(rect));
            self.record_surface_change(coord);
        }
    }
    // Until every affected baker has published, both ordinary and provisional
    // readers must see the independent safety mask. Without a baker, construct
    // a Tier 1 overlay directly from the selected immutable product.
    pub(super) fn step_obstacles(
        &mut self,
        active: &mut Vec<SourceObstacle>,
        order: impl Fn(Entity) -> nara_scene::EntityOrderKey,
    ) {
        active.clear();
        active.extend(
            self.obstacles
                .active
                .values()
                .map(|entry| entry.obstacle)
                .filter(|o| !self.obstacle_is_baked(o.entity)),
        );
        active.sort_unstable_by_key(|o| (order(o.entity), o.entity));
        let view = self.runtime.world.view();
        let inputs = active.iter().filter_map(|o| {
            WorldShape::from_pose(o.affine, o.center, o.obstacle.shape, o.obstacle.padding)
                .carve(o.center, Default::default())
                .obstacle(&view)
        });
        if self.runtime.replace_obstacles(inputs).is_err()
            || self.runtime.world.provisional_token().is_some()
        {
            return;
        }
        if self.runtime.world.next_dirty_tile().is_some()
            && self.carve_budget.0 > 0
            && let Ok(report) = self
                .runtime
                .carve_with_limits(self.carve_budget.0, self.carve_budget.1)
        {
            for publication in report.publications {
                for coord in publication.changes.static_tiles() {
                    self.record_surface_change(coord.into());
                }
            }
        }
    }
}

fn rectangle(bounds: SourceBounds) -> Rectangle<[f64; 2]> {
    Rectangle::from_corners(bounds.min.to_array(), bounds.max.to_array())
}

fn indexed(obstacle: SourceObstacle) -> GeomWithData<Rectangle<[f64; 2]>, Entity> {
    GeomWithData::new(rectangle(obstacle.bounds()), obstacle.entity)
}

fn overlap(config: NavTileConfig, bounds: SourceBounds) -> Option<super::grid::TileRange> {
    config.bake_overlap(bounds)
}
#[cfg(feature = "rollback")]
mod portable {
    use super::*;
    use crate::portable::{PortableNavError::Invalid, Reader, Result, Wire, Writer, check};
    impl Wire for ObstacleTracking {
        fn write(&self, w: &mut Writer) -> Result<()> {
            w.put(&self.revision)?;
            w.put(&self.seen_generation)?;
            w.rows(
                &self
                    .active
                    .iter()
                    .map(|(&e, entry)| {
                        let s = entry.obstacle;
                        (
                            e,
                            (
                                (s.obstacle, s.affine.to_cols_array()),
                                (s.center, (entry.revision, entry.seen)),
                            ),
                        )
                    })
                    .collect(),
            )
        }
        fn read(r: &mut Reader<'_>) -> Result<Self> {
            let mut state = Self {
                revision: r.get()?,
                seen_generation: r.get()?,
                ..Default::default()
            };
            check(state.revision < u64::MAX)?;
            for (e, ((obstacle, a), (center, (rev, seen)))) in r.rows()? {
                let source =
                    SourceObstacle::new(e, obstacle, Affine3A::from_cols_array(&a), center)
                        .ok_or(Invalid)?;
                check(rev <= state.revision && seen == state.seen_generation && obstacle.carve)?;
                obstacle.validate_portable()?;
                state.index.insert(indexed(source));
                state.active.insert(
                    e,
                    TrackedObstacle {
                        obstacle: source,
                        order: nara_scene::EntityOrderKey::Runtime(e),
                        revision: rev,
                        seen,
                    },
                );
            }
            Ok(state)
        }
    }
}
