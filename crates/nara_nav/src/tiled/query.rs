use glam::{DVec2, DVec3, Vec3Swizzles};
use nara_core::Vec3;
#[cfg(test)]
use std::sync::Arc;

use super::{
    NavMeshTile3d, NavTileCoord, NavTileRevision, TiledNavMesh3d, grid::TileRange, product::FaceId,
};
use crate::{
    NavPath3d, NavQueryFilter, NavReachability,
    query::{from_h, to_h},
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TiledNavRaycastHit {
    pub point: Vec3,
    /// Fraction along the segment in XZ.
    pub t: f32,
    pub tile: NavTileCoord,
    pub triangle: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TiledNavRaycastOutcome {
    NoSurface,
    Clear,
    Hit(TiledNavRaycastHit),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Projection {
    pub(super) position: DVec3,
    pub(super) face: FaceId,
}

#[derive(Clone, Debug)]
pub(crate) struct TiledCorridor {
    faces: Vec<(FaceId, u64)>,
    landings: Vec<(usize, usize)>,
}
impl PartialEq for TiledCorridor {
    fn eq(&self, other: &Self) -> bool {
        self.faces
            .iter()
            .map(|(face, _)| face)
            .eq(other.faces.iter().map(|(face, _)| face))
            && self.landings == other.landings
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct CorridorCursor {
    face: usize,
    crossing: Option<DVec2>,
    last: Option<hodox::identity::SurfaceKey>,
}

pub(crate) struct SurfaceStep {
    pub(crate) filter: hodox::filter::NavQueryFilter,
    pub(crate) end: DVec2,
    pub(crate) target: DVec3,
    pub(crate) distance: f64,
    pub(crate) max_snap_distance: f32,
}

impl TiledCorridor {
    pub(crate) fn landing(&self, waypoint: usize) -> Option<CorridorCursor> {
        let &(_, index) = self.landings.iter().find(|(exit, _)| *exit == waypoint)?;
        Some(CorridorCursor {
            face: index,
            crossing: None,
            last: None,
        })
    }

    pub(crate) fn at_goal(&self, cursor: CorridorCursor) -> bool {
        cursor.face + 1 == self.faces.len() && cursor.crossing.is_none()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SearchWatch {
    endpoints: [Option<TileRange>; 2],
    reached: Option<TileRange>,
}

impl SearchWatch {
    pub(crate) fn observes(&self, coord: NavTileCoord) -> bool {
        self.endpoints
            .into_iter()
            .chain([self.reached])
            .flatten()
            .any(|range| range.contains(coord))
    }

    fn visit(&mut self, coord: NavTileCoord) {
        let bounds = TileRange::around(coord);
        self.reached = Some(
            self.reached
                .map_or(bounds, |previous| previous.union(bounds)),
        );
    }
}

#[cfg(feature = "rollback")]
mod rollback {
    use nara_input::replay::CanonicalDigest;

    use crate::rollback::{DigestResult, dvec2, optional};

    use super::*;

    impl TiledCorridor {
        pub(crate) fn same_publication(&self, other: &Self) -> bool {
            self.faces == other.faces
        }

        pub(crate) fn write_digest(
            &self,
            grid: Option<&TiledNavMesh3d>,
            digest: &mut CanonicalDigest,
        ) -> DigestResult {
            digest.push_u64(self.faces.len() as u64);
            for &(face, publication) in &self.faces {
                face.tile.write_digest(digest);
                digest.push_u32(face.triangle);
                digest.push_bool(
                    grid.is_some_and(|grid| grid.published_face(face, publication).is_some()),
                );
            }
            for &(exit, index) in &self.landings {
                digest.push_u64(exit as u64);
                digest.push_u64(index as u64);
            }
            Ok(())
        }
    }

    impl CorridorCursor {
        pub(crate) fn write_digest(self, digest: &mut CanonicalDigest) -> DigestResult {
            digest.push_u64(self.face as u64);
            optional(digest, self.last, crate::rollback::surface_key)?;
            optional(digest, self.crossing, dvec2)
        }
    }

    impl SearchWatch {
        pub(crate) fn write_digest(self, digest: &mut CanonicalDigest) {
            for range in self.endpoints.into_iter().chain([self.reached]) {
                digest.push_bool(range.is_some());
                if let Some(range) = range {
                    range.write_digest(digest);
                }
            }
        }
    }
}

impl TiledNavMesh3d {
    /// Returns the closest allowed point in 3D, within `max_distance` world units.
    #[must_use]
    pub fn find_nearest_point(&self, point: Vec3, max_distance: f32) -> Option<Vec3> {
        self.find_nearest_point_with_filter(point, max_distance, &self.filter)
    }

    #[must_use]
    pub fn find_nearest_point_with_filter(
        &self,
        point: Vec3,
        max_distance: f32,
        filter: &NavQueryFilter,
    ) -> Option<Vec3> {
        self.project(
            point.as_dvec3() - self.source_to_local,
            max_distance,
            filter,
            true,
        )
        .map(|point| self.local_point(point.position))
    }

    /// Searches the stitched portals and pulls a height-aware path through the corridor.
    #[must_use]
    pub fn find_path(&self, start: Vec3, goal: Vec3, max_snap_distance: f32) -> Option<NavPath3d> {
        self.find_path_with_filter(start, goal, max_snap_distance, &self.filter)
    }

    #[must_use]
    pub fn find_path_with_filter(
        &self,
        start: Vec3,
        goal: Vec3,
        max_snap_distance: f32,
        filter: &NavQueryFilter,
    ) -> Option<NavPath3d> {
        self.find_path_observed(
            start.as_dvec3(),
            goal.as_dvec3(),
            max_snap_distance,
            filter,
            None,
        )
    }

    pub(crate) fn find_path_observed(
        &self,
        start: DVec3,
        goal: DVec3,
        max_snap_distance: f32,
        filter: &NavQueryFilter,
        mut watch: Option<&mut SearchWatch>,
    ) -> Option<NavPath3d> {
        let start = start - self.source_to_local;
        let goal = goal - self.source_to_local;
        if let Some(watch) = &mut watch {
            watch.endpoints =
                [start, goal].map(|point| self.projection_range(point, max_snap_distance));
        }
        let a = self
            .runtime
            .endpoint(to_h(start), max_snap_distance, filter)?;
        let b = self
            .runtime
            .endpoint(to_h(goal), max_snap_distance, filter)?;
        let view = self.runtime.world.view();
        let plan = |target| {
            self.runtime
                .plan(a, to_h(goal), Some(target), filter, false)
        };
        let output = plan(b).or_else(|| {
            let tile = view.tile(b.key.tile)?;
            for (&sheet, &face) in tile.sheets().iter().zip(tile.logical_faces()) {
                let mut other = b;
                other.key.sheet = sheet;
                other.key.face = face;
                if other.key != b.key
                    && view
                        .query()
                        .validate_location(other, self.runtime.filter(filter))
                        .is_some()
                    && let Some(result) = plan(other)
                {
                    return Some(result);
                }
            }
            None
        });
        let Some((output, _)) = output else {
            if let Some(watch) = watch {
                for &coord in self.tiles.keys() {
                    watch.visit(coord);
                }
            }
            return None;
        };
        let mut path = NavPath3d::from_output(
            &self.runtime,
            output,
            self.source_to_local,
            self.identity.clone(),
            |id| self.off_mesh_link_revision(id),
        )?;
        let mut revisions = Vec::new();
        let mut faces = Vec::new();
        let mut landings = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for key in path.corridor.surfaces() {
            let coord = NavTileCoord::from(key.tile);
            let tile = self.tile(coord)?;
            if let Some(w) = &mut watch {
                w.visit(coord);
            }
            if seen.insert(coord) {
                revisions.push(NavTileRevision {
                    coord,
                    generation: tile.generation,
                });
            }
            if let Some(marker) = path.links().get(landings.len())
                && let Some(link) = view.link(self.runtime.ids[&marker.id])
                && key == link.faces[usize::from(!marker.reverse)]
            {
                landings.push((marker.start_index + 1, faces.len()));
            }
            faces.push((
                FaceId {
                    tile: coord,
                    triangle: view.tile(key.tile)?.resolve_face(key)?,
                },
                tile.publication,
            ));
        }
        path.set_tiles(revisions, TiledCorridor { faces, landings });
        Some(path)
    }
    pub fn minimum_cost(&self, filter: &NavQueryFilter) -> f64 {
        let costs = std::array::from_fn(|area| {
            self.minimum_area_costs[area]
                .first_key_value()
                .map_or(f32::INFINITY, |(&bits, _)| f32::from_bits(bits))
        });
        filter.minimum_present_cost(&costs)
    }

    #[must_use]
    pub fn reachability(
        &self,
        start: Vec3,
        goal: Vec3,
        max_snap_distance: f32,
    ) -> NavReachability<NavPath3d> {
        if self.tiles.is_empty() {
            NavReachability::Unknown
        } else {
            self.find_path(start, goal, max_snap_distance)
                .map_or(NavReachability::Unreachable, NavReachability::Reachable)
        }
    }

    /// Traces XZ through the walkable triangles and their stitched seam intervals, starting
    /// on the floor nearest `start.y` at its XZ position.
    #[must_use]
    pub fn raycast(&self, start: Vec3, end: Vec3) -> TiledNavRaycastOutcome {
        self.raycast_with_filter(start, end, &self.filter)
    }

    #[must_use]
    pub fn raycast_with_filter(
        &self,
        start: Vec3,
        end: Vec3,
        filter: &NavQueryFilter,
    ) -> TiledNavRaycastOutcome {
        let view = self.runtime.world.view();
        let ray = view.query().nav_raycast(
            to_h(start.as_dvec3() - self.source_to_local),
            to_h(end.as_dvec3() - self.source_to_local),
            self.runtime.filter(filter),
        );
        match ray.outcome {
            hodox::NavRaycastOutcome::NoSurface => TiledNavRaycastOutcome::NoSurface,
            hodox::NavRaycastOutcome::Clear => TiledNavRaycastOutcome::Clear,
            hodox::NavRaycastOutcome::Hit => {
                let k = ray.last.unwrap();
                TiledNavRaycastOutcome::Hit(TiledNavRaycastHit {
                    point: self.local_point(from_h(ray.position)),
                    t: ray.t as f32,
                    tile: k.tile.into(),
                    triangle: view.tile(k.tile).unwrap().resolve_face(k).unwrap(),
                })
            }
        }
    }
    pub(crate) fn remaining_is_open(
        &self,
        path: &NavPath3d,
        cursor: CorridorCursor,
        filter: &NavQueryFilter,
        next: usize,
        committed: bool,
    ) -> bool {
        if !path.belongs_to(&self.identity) {
            return false;
        }
        // A later closure must not pull a committed agent back over a valid span.
        // Keep the plan stamp until landing so the remaining route is rechecked.
        if committed && let Some(marker) = path.active_link(next) {
            return self.links.entries.get(&marker.id).is_some_and(|link| {
                link.policy.permits(true)
                    && filter.area_mask.contains(marker.area)
                    && link
                        .anchors
                        .iter()
                        .all(|anchor| self.walkable(anchor.face, filter))
            });
        }
        let mut suffix;
        let corridor = if cursor.face == 0 {
            &path.corridor
        } else {
            suffix = path.corridor.clone();
            if !suffix.advance_to_visit(cursor.face) {
                return false;
            }
            &suffix
        };
        self.runtime.valid_since(corridor, path.sequence)
            && path
                .links()
                .iter()
                .filter(|link| link.start_index + 1 >= next)
                .all(|link| {
                    self.off_mesh_link_revision(link.id) == Some(link.revision)
                        && filter.area_mask.contains(link.area)
                        && self
                            .off_mesh_link_policy(link.id)
                            .is_some_and(|policy| policy.permits(false))
                })
            && path
                .tiled_corridor()
                .and_then(|corridor| corridor.faces.get(cursor.face..))
                .is_some_and(|faces| {
                    !faces.is_empty()
                        && faces.iter().all(|&(face, publication)| {
                            self.published_face(face, publication).is_some()
                                && self.walkable(face, filter)
                        })
                })
    }

    pub(crate) fn constrain_step(
        &self,
        path: &NavPath3d,
        mut cursor: CorridorCursor,
        start: DVec3,
        step: SurfaceStep,
    ) -> Option<(DVec3, CorridorCursor, bool)> {
        if !path.belongs_to(&self.identity) {
            return None;
        }
        let corridor = path.tiled_corridor()?;
        let &(face, pub_id) = corridor.faces.get(cursor.face)?;
        self.published_face(face, pub_id)?;
        let source = start - self.source_to_local;
        let view = self.runtime.world.view();
        let f = step.filter;
        let mut key = cursor
            .last
            .or_else(|| path.corridor.surfaces().nth(cursor.face))?;
        let mut point = to_h(source);
        if let Some(crossing) = cursor.crossing {
            point.x = crossing.x;
            point.z = crossing.y;
        }
        let location = hodox::SurfaceLocation3d { key, point };
        let start_hit = view.query().validate_location(location, f).or_else(|| {
            let tile = view.tile(key.tile)?;
            let i = tile.resolve_face(key)?;
            let y = tile.height_at(i, point.x, point.z)?;
            view.query().validate_location(
                hodox::SurfaceLocation3d {
                    key,
                    point: hodox::verim::DVec3::new(point.x, y, point.z),
                },
                f,
            )
        })?;
        if (from_h(start_hit.point) - source).length() > f64::from(step.max_snap_distance).max(1e-5)
        {
            return None;
        }
        let offset = from_h(start_hit.point) - source;
        if offset.length() > 1e-5 {
            let p = source + offset.clamp_length_max(step.distance);
            cursor.crossing = Some(p.xz());
            return Some((p + self.source_to_local, cursor, false));
        }
        let end = to_h(DVec3::new(step.end.x, start.y, step.end.y) - self.source_to_local);
        let ray = view.query().nav_raycast_from(start_hit, end, f);
        let mut position = from_h(ray.position);
        key = ray.last?;
        if let Some(next) = path.corridor.surfaces().nth(cursor.face + 1)
            && next.tile != key.tile
            && position
                .xz()
                .distance((step.target - self.source_to_local).xz())
                < 1e-6
            && (position.y - (step.target - self.source_to_local).y).abs() > 1e-6
            && let Some(hit) = view.query().validate_location(
                hodox::SurfaceLocation3d {
                    key: next,
                    point: to_h(step.target - self.source_to_local),
                },
                f,
            )
        {
            key = next;
            position = from_h(hit.point);
        }
        cursor.face += path
            .corridor
            .surfaces()
            .skip(cursor.face)
            .position(|k| k == key)
            .unwrap_or_default();
        // The visit itself already retains the full key on the planned route.
        cursor.last = (path.corridor.surfaces().nth(cursor.face) != Some(key)).then_some(key);
        cursor.crossing = None;
        let delta = position - source;
        if delta.length() > step.distance + 1e-8 {
            if key.tile != face.tile.into() && delta.y.abs() > 1e-6 {
                position.y = source.y
                    + delta.y.signum()
                        * (step.distance.powi(2) - delta.xz().length_squared())
                            .max(0.)
                            .sqrt();
                cursor.crossing = Some(position.xz());
            } else {
                position = source + delta.clamp_length_max(step.distance);
            }
        }
        Some((
            position + self.source_to_local,
            cursor,
            ray.outcome == hodox::NavRaycastOutcome::Hit,
        ))
    }

    fn local_point(&self, point: DVec3) -> Vec3 {
        (point + self.source_to_local).as_vec3()
    }

    pub(crate) fn can_project_start(
        &self,
        point: DVec3,
        snap: f32,
        filter: &NavQueryFilter,
    ) -> bool {
        self.path_start(point - self.source_to_local, snap, filter)
            .is_some()
    }

    fn path_start(&self, point: DVec3, snap: f32, filter: &NavQueryFilter) -> Option<Projection> {
        self.project(point, snap, filter, false)
            .filter(|start| self.walkable(start.face, filter))
    }

    pub(super) fn project(
        &self,
        point: DVec3,
        distance: f32,
        filter: &NavQueryFilter,
        allowed_only: bool,
    ) -> Option<Projection> {
        let hit = if allowed_only {
            self.runtime.nearest(to_h(point), distance, filter)
        } else {
            self.runtime.endpoint(to_h(point), distance, filter)
        }?;
        let face = FaceId {
            tile: hit.key.tile.into(),
            triangle: self
                .runtime
                .world
                .view()
                .tile(hit.key.tile)?
                .resolve_face(hit.key)?,
        };
        self.walkable(face, filter).then_some(Projection {
            position: from_h(hit.point),
            face,
        })
    }

    fn projection_range(&self, point: DVec3, distance: f32) -> Option<TileRange> {
        if !point.is_finite() || !distance.is_finite() || distance < 0.0 {
            return None;
        }
        let xz = point.xz();
        let radius = DVec2::splat(f64::from(distance));
        self.source_config.overlapping(xz - radius, xz + radius)
    }

    pub(super) fn walkable(&self, face: FaceId, filter: &NavQueryFilter) -> bool {
        let view = self.view();
        let coord = face.tile.into();
        view.tile(coord)
            .and_then(|t| t.areas().get(face.triangle as usize))
            .is_some_and(|area| {
                filter
                    .area_mask
                    .contains(crate::NavAreaId(area.index() as u8))
            })
            && !view.masked_faces(coord).contains(&face.triangle)
    }

    fn published_face(&self, face: FaceId, publication: u64) -> Option<&NavMeshTile3d> {
        self.tile(face.tile).filter(|tile| {
            tile.publication == publication
                && self
                    .view()
                    .tile(face.tile.into())
                    .is_some_and(|t| (face.triangle as usize) < t.triangles().len())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NavAreaId, NavMesh3dAsset, NavMeshTile3d};

    #[cfg(feature = "rollback")]
    #[test]
    fn discarded_paths_reject_reused_generations_and_out_of_bounds_faces() {
        let coord = NavTileCoord::new(0, 0);
        let mut world = nara_ecs::World::new();
        world.insert_resource(TiledNavMesh3d::default());
        let saved = crate::rollback::NavCheckpoint3d::capture(&world, |_| true);
        let triangle = [Vec3::ZERO, Vec3::X * 4.0, Vec3::Z * 4.0];
        let start = Vec3::new(3.0, 0.0, 3.0);
        let goal = Vec3::new(3.5, 0.0, 3.5);
        let path = {
            let mut grid = world.resource_mut::<TiledNavMesh3d>();
            let mesh = NavMesh3dAsset::new(
                vec![
                    triangle[0],
                    triangle[1],
                    triangle[2],
                    Vec3::new(4.0, 0.0, 4.0),
                ],
                vec![[0, 1, 2], [1, 3, 2]],
            )
            .unwrap();
            grid.insert_tile(coord, NavMeshTile3d::new(mesh)).unwrap();
            let path = grid.find_path(start, goal, 0.0).unwrap();
            assert_eq!(path.tiled_corridor().unwrap().faces[0].0.triangle, 1);
            assert!(grid.is_path_current(&path));
            path
        };

        saved.restore(&mut world);
        let mesh = NavMesh3dAsset::new(triangle.to_vec(), vec![[0, 1, 2]]).unwrap();
        let replacement = NavMeshTile3d::new(mesh);
        let mut grid = world.resource_mut::<TiledNavMesh3d>();
        grid.insert_tile(coord, replacement.clone()).unwrap();
        let mut independent = TiledNavMesh3d::default();
        independent.insert_tile(coord, replacement).unwrap();
        let step = || SurfaceStep {
            filter: grid.runtime.filter(grid.filter()),
            end: goal.as_dvec3().xz(),
            target: goal.as_dvec3(),
            distance: 1.0,
            max_snap_distance: 0.0,
        };
        for grid in [&*grid, &independent] {
            assert_eq!(
                grid.tile_generation(coord),
                Some(path.tile_corridor()[0].generation)
            );
            assert!(!grid.is_path_current(&path));
            assert!(
                grid.constrain_step(&path, CorridorCursor::default(), start.as_dvec3(), step())
                    .is_none()
            );
        }

        let mut corridor = path.tiled_corridor().unwrap().clone();
        corridor.faces[0].1 = grid.tile(coord).unwrap().publication;
        let invalid = NavPath3d::tiled(
            vec![start.as_dvec3(), goal.as_dvec3()],
            DVec3::ZERO,
            Arc::clone(grid.identity()),
            path.tile_corridor().to_vec(),
            corridor,
            Vec::new(),
        );
        assert!(!grid.is_path_current(&invalid));
        assert!(
            grid.constrain_step(
                &invalid,
                CorridorCursor::default(),
                start.as_dvec3(),
                step()
            )
            .is_none()
        );
    }

    #[test]
    fn minimum_cost_uses_only_resident_area_ids_including_filter_overrides() {
        let mut grid = TiledNavMesh3d::default();
        let first = NavTileCoord::new(0, 0);
        let second = NavTileCoord::new(1, 0);
        let inexpensive = NavAreaId(63);
        let tile = |x, area| {
            let origin = Vec3::X * x;
            let mut costs = [4.0; 64];
            costs[63] = 0.125;
            NavMeshTile3d::new(
                NavMesh3dAsset::new(
                    vec![origin, origin + Vec3::X, origin + Vec3::Z],
                    vec![[0, 1, 2]],
                )
                .unwrap()
                .with_areas(vec![area], costs)
                .unwrap(),
            )
        };
        let mut filter = NavQueryFilter::default();
        filter.set_area_cost(inexpensive, 0.25).unwrap();
        grid.insert_tile(first, tile(0.0, NavAreaId(0))).unwrap();
        assert_eq!(grid.minimum_cost(&filter), 4.0);
        grid.insert_tile(second, tile(16.0, inexpensive)).unwrap();
        assert_eq!(grid.minimum_cost(&filter), 0.25);
        grid.remove_tile(second).unwrap();
        assert_eq!(grid.minimum_cost(&filter), 4.0);
    }
}
#[cfg(feature = "rollback")]
mod portable {
    use super::*;
    use crate::portable::{Reader, Result, Wire, Writer, check, record};
    record!(CorridorCursor, face, crossing, last);
    record!(SearchWatch, endpoints, reached);
    record!(Projection, position, face);
    impl Wire for TiledCorridor {
        fn write(&self, w: &mut Writer) -> Result<()> {
            w.put(&self.faces.len())?;
            for (f, p) in &self.faces {
                w.put(f)?;
                w.publication(*p)?;
            }
            w.put(&self.landings)
        }
        fn read(r: &mut Reader<'_>) -> Result<Self> {
            let faces = (0..r.count::<(FaceId, u64)>()?)
                .map(|_| Ok((r.get()?, r.publication()?)))
                .collect::<Result<Vec<_>>>()?;
            let landings = r.get::<Vec<(usize, usize)>>()?;
            check(landings.iter().all(|&(_, i)| i < faces.len()))?;
            Ok(Self { faces, landings })
        }
    }
}
