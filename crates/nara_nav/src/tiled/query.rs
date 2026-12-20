use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use glam::{DVec2, DVec3, Vec3Swizzles};
use nara_core::Vec3;

use crate::{
    NavPath3d, NavPathLink3d, NavQueryFilter, NavReachability,
    query::{
        SurfaceTriangle,
        funnel::{self, PortalEdge},
        horizontal_rounding, signed_distance,
    },
    search::{DirectedLink, SearchQueue},
};

use super::{
    NavMeshTile3d, NavTileCoord, NavTileRevision, TiledNavMesh3d,
    grid::TileRange,
    seam::{FaceId, Portal, PortalId},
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

#[derive(Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum Arrival {
    Start,
    Goal,
    Portal(PortalId),
    Link(DirectedLink),
}

#[derive(Clone, Copy)]
struct Entry {
    fraction: f64,
    via: Option<PortalId>,
}

struct Trace {
    fraction: f64,
    hit: Projection,
    corridor: Option<Vec<PortalId>>,
}

#[derive(Clone, Debug)]
pub(crate) struct TiledCorridor {
    faces: Vec<(FaceId, u64)>,
    portals: Vec<Crossing>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Crossing {
    Portal(PortalEdge),
    Link { exit_waypoint: usize },
}

impl PartialEq for TiledCorridor {
    fn eq(&self, other: &Self) -> bool {
        self.faces
            .iter()
            .map(|(face, _)| face)
            .eq(other.faces.iter().map(|(face, _)| face))
            && self.portals == other.portals
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct CorridorCursor {
    face: usize,
    crossing: Option<DVec2>,
}

pub(crate) struct SurfaceStep {
    pub(crate) end: DVec2,
    pub(crate) target: DVec3,
    pub(crate) distance: f64,
    pub(crate) max_snap_distance: f32,
}

impl TiledCorridor {
    pub(crate) fn landing(&self, waypoint: usize) -> Option<CorridorCursor> {
        let index = self.portals.iter().position(|edge| {
            *edge
                == Crossing::Link {
                    exit_waypoint: waypoint,
                }
        })?;
        Some(CorridorCursor {
            face: index + 1,
            crossing: None,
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

    use crate::rollback::{DigestResult, dvec2, dvec3, optional};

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
            digest.push_u64(self.portals.len() as u64);
            for edge in &self.portals {
                match edge {
                    Crossing::Link { exit_waypoint } => {
                        digest.push_bool(true);
                        digest.push_u64(*exit_waypoint as u64);
                    }
                    Crossing::Portal(edge) => {
                        digest.push_bool(false);
                        for point in edge.outgoing.into_iter().chain(edge.incoming) {
                            dvec3(digest, point)?;
                        }
                    }
                }
            }
            Ok(())
        }
    }

    impl CorridorCursor {
        pub(crate) fn write_digest(self, digest: &mut CanonicalDigest) -> DigestResult {
            digest.push_u64(self.face as u64);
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
        let start = self.path_start(start, max_snap_distance, filter)?;
        let goals = self.goal_faces(goal, max_snap_distance, filter)?;
        let position = goals.first()?.position;
        let end_face = |face| goals.binary_search_by_key(&face, |goal| goal.face).ok();
        // A discounted jump can beat even a straight, unobstructed surface route.
        let minimum = self
            .links
            .entries
            .values()
            .filter(|link| {
                link.policy == crate::OffMeshLinkPolicy::Open
                    && filter.area_mask.contains(link.spec.area)
            })
            .fold(self.minimum_cost(filter), |cost, link| {
                let directional = |p: Projection| {
                    filter.cost(link.spec.area, self.tiles[&p.face.tile].mesh.area_costs())
                        * f64::from(link.spec.cost_multiplier)
                };
                let [a, b] = link.anchors;
                let cost = cost.min(directional(a));
                if link.spec.bidirectional {
                    cost.min(directional(b))
                } else {
                    cost
                }
            });
        let estimate = |point: DVec3| minimum * point.distance(position);

        if self.cost(start.face, filter) == minimum
            && goals
                .iter()
                .any(|goal| self.cost(goal.face, filter) == minimum)
        {
            let trace = self.trace(start, position.xz(), filter, Some(&goals));
            if let Some(corridor) = trace.corridor
                && corridor
                    .iter()
                    .all(|&id| self.cost(self.portal(id).to, filter) == minimum)
                && let Some(goal) = end_face(trace.hit.face).map(|index| goals[index])
            {
                let path = self.make_path(start, goal, corridor.into_iter().map(Arrival::Portal));
                if path.points().len() <= 2 {
                    return Some(path);
                }
            }
        }

        let mut queue = SearchQueue::default();
        queue.offer(
            Arrival::Start,
            0.0,
            estimate(start.position),
            Arrival::Start,
        );
        while let Some((arrival, cost)) = queue.pop() {
            let Projection { position, face } = match arrival {
                Arrival::Start => start,
                Arrival::Goal => {
                    let corridor = queue.trace_between(arrival, Arrival::Start, Arrival::Goal);
                    let face = match corridor.last() {
                        Some(Arrival::Portal(id)) => self.portal(*id).to,
                        Some(Arrival::Link(key)) => self.links.traverse(*key).2.face,
                        _ => start.face,
                    };
                    return Some(self.make_path(start, goals[end_face(face)?], corridor));
                }
                Arrival::Link(key) => self.links.traverse(key).2,
                Arrival::Portal(id) => {
                    let portal = self.portal(id);
                    Projection {
                        position: midpoint(portal.incoming),
                        face: portal.to,
                    }
                }
            };
            if let Some(watch) = &mut watch {
                watch.visit(face.tile);
            }
            let area_cost = self.cost(face, filter);
            if let Some(goal) = end_face(face).map(|index| goals[index]) {
                queue.offer(
                    Arrival::Goal,
                    cost + position.distance(goal.position) * area_cost,
                    0.0,
                    arrival,
                );
            }
            for key in self.links.outgoing(face) {
                let (link, from, to) = self.links.traverse(key);
                if filter.area_mask.contains(link.area) && self.walkable(to.face, filter) {
                    let crossing = from.position.distance(to.position)
                        * f64::from(link.cost_multiplier)
                        * filter.cost(link.area, self.tiles[&face.tile].mesh.area_costs());
                    queue.offer(
                        Arrival::Link(key),
                        cost + position.distance(from.position) * area_cost + crossing,
                        estimate(to.position),
                        arrival,
                    );
                }
            }
            for (id, portal) in self.tiles[&face.tile].neighbors(face) {
                if self.walkable(portal.to, filter) {
                    let from = midpoint(portal.outgoing);
                    let to = midpoint(portal.incoming);
                    let distance = position.distance(from) + from.distance(to);
                    queue.offer(
                        Arrival::Portal(id),
                        cost + distance * area_cost,
                        estimate(to),
                        arrival,
                    );
                }
            }
        }
        None
    }

    fn minimum_cost(&self, filter: &NavQueryFilter) -> f64 {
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
        if !end.is_finite() {
            return TiledNavRaycastOutcome::NoSurface;
        }
        let Some(origin) = self.vertical_projection(start.as_dvec3(), filter) else {
            return TiledNavRaycastOutcome::NoSurface;
        };
        let result = self.trace(
            origin,
            (end.as_dvec3() - self.source_to_local).xz(),
            filter,
            None,
        );
        if result.fraction == 1.0 {
            TiledNavRaycastOutcome::Clear
        } else {
            TiledNavRaycastOutcome::Hit(TiledNavRaycastHit {
                point: self.local_point(result.hit.position),
                t: result.fraction as f32,
                tile: result.hit.face.tile,
                triangle: result.hit.face.triangle,
            })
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
        path.links()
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
        let triangle_at = |index| {
            let &(face, publication) = corridor.faces.get(index)?;
            let tile = self.published_face(face, publication)?;
            Some(SurfaceTriangle::new(&tile.mesh, face.triangle))
        };
        let mut position = start - self.source_to_local;
        let mut budget = step.distance;
        let maximum_snap = f64::from(step.max_snap_distance);
        let snap = |position: DVec3, anchor: DVec3| {
            maximum_snap.is_finite()
                && maximum_snap >= 0.0
                && (position.distance(anchor) <= maximum_snap
                    || (position - anchor)
                        .abs()
                        .cmple(rounding_3d(position + self.source_to_local))
                        .all())
        };
        if let Some(crossing) = cursor.crossing {
            triangle_at(cursor.face)?;
            triangle_at(cursor.face + 1)?;
            let Crossing::Portal(portal) = *corridor.portals.get(cursor.face)? else {
                return None;
            };
            let [outgoing, incoming] = portal_at(portal, crossing)?;
            let anchor = outgoing.with_y(
                position
                    .y
                    .clamp(outgoing.y.min(incoming.y), outgoing.y.max(incoming.y)),
            );
            if !snap(position, anchor) {
                return None;
            }
            if !advance(&mut position, anchor, &mut budget)
                || !advance(&mut position, incoming, &mut budget)
            {
                return Some((position + self.source_to_local, cursor, false));
            }
            cursor.face += 1;
            cursor.crossing = None;
            return Some((position + self.source_to_local, cursor, false));
        }

        let triangle = triangle_at(cursor.face)?;
        let rounding = rounding_3d(position + self.source_to_local);
        let anchor = triangle
            .vertical_point(position.xz(), rounding.xz())
            .unwrap_or_else(|| triangle.closest(position));
        let rounded = (position - anchor)
            .abs()
            .cmple(rounding.with_y(triangle.height_rounding(rounding)))
            .all();
        if !rounded && !snap(position, anchor) {
            return None;
        }
        if !rounded {
            advance(&mut position, anchor, &mut budget);
            return Some((position + self.source_to_local, cursor, false));
        }
        if !advance(&mut position, anchor, &mut budget) {
            return Some((position + self.source_to_local, cursor, false));
        }

        let origin = position.xz();
        let end = step.end - self.source_to_local.xz();
        let direction = end - origin;
        let tolerance = trace_tolerance(origin, end);
        let fraction_tolerance = tolerance / direction.length().max(tolerance);
        let mut entry = 0.0;
        let clamped = loop {
            let triangle = triangle_at(cursor.face)?;
            let exit = segment_exit(&triangle, origin, end, entry, tolerance);
            let crossing = corridor.portals.get(cursor.face).and_then(|&edge| {
                let Crossing::Portal(portal) = edge else {
                    return None;
                };
                let [left, right] = portal.outgoing.map(|point| point.xz());
                let (fraction, along) = funnel::crossing(origin, direction, left, right, entry)?;
                (direction.length_squared() <= tolerance * tolerance
                    || (fraction - exit).abs() <= fraction_tolerance)
                    .then(|| {
                        (
                            fraction,
                            portal.outgoing[0].lerp(portal.outgoing[1], along),
                            portal.incoming[0].lerp(portal.incoming[1], along),
                        )
                    })
            });
            let Some((fraction, outgoing, incoming)) = crossing else {
                let reached_edge = advance(
                    &mut position,
                    triangle.surface_point(origin.lerp(end, exit)),
                    &mut budget,
                );
                break reached_edge && exit < 1.0;
            };
            triangle_at(cursor.face + 1)?;
            if !advance(&mut position, outgoing, &mut budget) {
                break false;
            }
            if outgoing != incoming {
                if (step.target - (outgoing + self.source_to_local))
                    .abs()
                    .cmple(rounding_3d(outgoing + self.source_to_local))
                    .all()
                {
                    break false;
                }
                if !advance(&mut position, incoming, &mut budget) {
                    cursor.crossing = Some(outgoing.xz());
                    break false;
                }
            }
            cursor.face += 1;
            entry = fraction;
        };
        Some((position + self.source_to_local, cursor, clamped))
    }

    fn local_point(&self, point: DVec3) -> Vec3 {
        (point + self.source_to_local).as_vec3()
    }

    fn triangle(&self, face: FaceId) -> SurfaceTriangle {
        SurfaceTriangle::new(&self.tiles[&face.tile].mesh, face.triangle)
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
        let range = self.projection_range(point, distance)?;
        self.best_projection(point, range, filter, |coord| {
            let tile = self.tile(coord)?;
            tile.mesh.surface_index().project(point, distance, |id| {
                let allowed = self.walkable(
                    FaceId {
                        tile: coord,
                        triangle: id,
                    },
                    filter,
                );
                (!allowed_only || allowed).then_some(allowed)
            })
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

    fn goal_faces(
        &self,
        point: DVec3,
        distance: f32,
        filter: &NavQueryFilter,
    ) -> Option<Vec<Projection>> {
        let range = self.projection_range(point, distance)?;
        let primary = self.project(point, distance, filter, false)?;
        if !self.walkable(primary.face, filter) {
            return None;
        }
        let rounding = 64.0 * f64::EPSILON * primary.position.abs().max_element().max(1.0);
        let limit = f64::from(distance).min(primary.position.distance(point) + rounding);
        let mut goals = Vec::new();
        self.visit_tiles(range, |tile| {
            for (_, projected) in self.tiles[&tile]
                .mesh
                .surface_index()
                .nearest_projections(point, limit)
            {
                let face = FaceId {
                    tile,
                    triangle: projected.triangle,
                };
                if projected.position.distance(primary.position) <= rounding
                    && self.walkable(face, filter)
                {
                    goals.push(Projection {
                        face,
                        position: primary.position,
                    });
                }
            }
        });
        goals.sort_unstable_by_key(|goal| goal.face);
        Some(goals)
    }

    fn vertical_projection(
        &self,
        local_point: DVec3,
        filter: &NavQueryFilter,
    ) -> Option<Projection> {
        let tolerance = horizontal_rounding(local_point.xz());
        let point = local_point - self.source_to_local;
        let range = self
            .source_config
            .overlapping(point.xz() - tolerance, point.xz() + tolerance)?;
        self.best_projection(point, range, filter, |coord| {
            self.tile(coord)?
                .mesh
                .surface_index()
                .vertical_projection(point, tolerance, |id| {
                    self.walkable(
                        FaceId {
                            tile: coord,
                            triangle: id,
                        },
                        filter,
                    )
                })
        })
        .filter(|candidate| self.walkable(candidate.face, filter))
    }

    fn best_projection(
        &self,
        point: DVec3,
        range: TileRange,
        filter: &NavQueryFilter,
        mut project: impl FnMut(NavTileCoord) -> Option<crate::query::Projection>,
    ) -> Option<Projection> {
        let mut best = None;
        self.visit_tiles(range, |tile| {
            if let Some(projected) = project(tile) {
                let face = FaceId {
                    tile,
                    triangle: projected.triangle,
                };
                let rank = (
                    projected.position.distance_squared(point),
                    !self.walkable(face, filter),
                    face,
                );
                if best.as_ref().is_none_or(|(previous, _)| rank < *previous) {
                    best = Some((
                        rank,
                        Projection {
                            position: projected.position,
                            face,
                        },
                    ));
                }
            }
        });
        best.map(|(_, point)| point)
    }

    fn visit_tiles(&self, range: TileRange, mut visit: impl FnMut(NavTileCoord)) {
        if range.len() <= self.tiles.len() as u64 {
            range
                .iter()
                .filter(|coord| self.tiles.contains_key(coord))
                .for_each(visit);
        } else {
            for &[x, z] in self.coverage.locate_in_envelope(range.envelope()) {
                let coord = NavTileCoord::new(x as i32, z as i32);
                if self.tiles.contains_key(&coord) {
                    visit(coord);
                }
            }
        }
    }

    pub(super) fn walkable(&self, face: FaceId, filter: &NavQueryFilter) -> bool {
        self.tile(face.tile).is_some_and(|tile| {
            tile.mesh
                .triangle_areas()
                .get(face.triangle as usize)
                .is_some_and(|&area| {
                    filter.area_mask.contains(area) && !tile.blocked.contains(&face.triangle)
                })
        })
    }

    fn published_face(&self, face: FaceId, publication: u64) -> Option<&NavMeshTile3d> {
        self.tile(face.tile).filter(|tile| {
            tile.publication == publication
                && (face.triangle as usize) < tile.mesh.triangles().len()
        })
    }

    fn cost(&self, face: FaceId, filter: &NavQueryFilter) -> f64 {
        self.tile(face.tile)
            .and_then(|tile| {
                let &area = tile.mesh.triangle_areas().get(face.triangle as usize)?;
                Some(filter.cost(area, tile.mesh.area_costs()))
            })
            .unwrap_or(f64::INFINITY)
    }

    fn portal(&self, id: PortalId) -> Portal {
        self.tiles[&id.tile].portal(id)
    }

    fn make_path(
        &self,
        start: Projection,
        goal: Projection,
        ids: impl IntoIterator<Item = Arrival>,
    ) -> NavPath3d {
        let mut seen = HashSet::new();
        let mut stamps = Vec::new();
        let mut stamp = |coord| {
            if seen.insert(coord) {
                stamps.push(NavTileRevision {
                    coord,
                    generation: self.tiles[&coord].generation,
                });
            }
        };
        stamp(start.face.tile);
        let mut faces = vec![(start.face, self.tiles[&start.face.tile].publication)];
        let mut portals = Vec::new();
        let mut section = Vec::new();
        let mut origin = start.position;
        let mut points = vec![origin];
        let mut links = Vec::new();
        for arrival in ids {
            let face = match arrival {
                Arrival::Portal(id) => {
                    let Portal {
                        to,
                        outgoing,
                        incoming,
                    } = self.portal(id);
                    let edge = PortalEdge { outgoing, incoming };
                    section.push(edge);
                    portals.push(Crossing::Portal(edge));
                    to
                }
                Arrival::Link(key) => {
                    let (spec, from, to) = self.links.traverse(key);
                    points.extend(
                        funnel::pull(&section, origin, from.position)
                            .into_iter()
                            .skip(1),
                    );
                    section.clear();
                    links.push(NavPathLink3d {
                        id: key.id,
                        reverse: key.reverse,
                        revision: self.off_mesh_link_revision(key.id).unwrap(),
                        tag: spec.tag,
                        area: spec.area,
                        start_index: points.len() - 1,
                    });
                    portals.push(Crossing::Link {
                        exit_waypoint: points.len(),
                    });
                    points.push(to.position);
                    origin = to.position;
                    to.face
                }
                Arrival::Start | Arrival::Goal => continue,
            };
            stamp(face.tile);
            faces.push((face, self.tiles[&face.tile].publication));
        }
        points.extend(
            funnel::pull(&section, origin, goal.position)
                .into_iter()
                .skip(1),
        );
        NavPath3d::tiled(
            points,
            self.source_to_local,
            Arc::clone(&self.identity),
            stamps,
            TiledCorridor { faces, portals },
            links,
        )
    }

    fn trace(
        &self,
        start: Projection,
        end: DVec2,
        filter: &NavQueryFilter,
        goals: Option<&[Projection]>,
    ) -> Trace {
        let origin = start.position.xz();
        let direction = end - origin;
        let tolerance = trace_tolerance(origin, end);
        let fraction_tolerance = tolerance / direction.length().max(tolerance);
        let mut result = Trace {
            fraction: 0.0,
            hit: start,
            corridor: None,
        };
        let mut entries = HashMap::from([(
            start.face,
            Entry {
                fraction: 0.0,
                via: None,
            },
        )]);
        let mut pending = VecDeque::from([start.face]);
        while let Some(face) = pending.pop_front() {
            let entry = entries[&face].fraction;
            let triangle = self.triangle(face);
            let exit = segment_exit(&triangle, origin, end, entry, tolerance);
            if exit > result.fraction {
                result.fraction = exit;
                result.hit = Projection {
                    position: triangle.surface_point(origin.lerp(end, exit)),
                    face,
                };
            }
            if exit == 1.0
                && goals
                    .is_none_or(|goals| goals.binary_search_by_key(&face, |goal| goal.face).is_ok())
            {
                if goals.is_some() {
                    result.hit = Projection {
                        position: triangle.surface_point(end),
                        face,
                    };
                    let mut corridor = Vec::new();
                    let mut current = face;
                    while let Some(id) = entries[&current].via {
                        corridor.push(id);
                        current = id.source();
                    }
                    corridor.reverse();
                    result.corridor = Some(corridor);
                }
                break;
            }
            for (id, portal) in self.tiles[&face.tile].neighbors(face) {
                let [left, right] = portal.outgoing.map(|point| point.xz());
                if self.walkable(portal.to, filter)
                    && let Some((fraction, _)) =
                        funnel::crossing(origin, direction, left, right, entry)
                    && fraction <= exit + fraction_tolerance
                    && entries
                        .get(&portal.to)
                        .is_none_or(|other| fraction < other.fraction)
                {
                    entries.insert(
                        portal.to,
                        Entry {
                            fraction,
                            via: Some(id),
                        },
                    );
                    pending.push_back(portal.to);
                }
            }
        }
        result
    }
}

fn trace_tolerance(start: DVec2, end: DVec2) -> f64 {
    64.0 * f64::EPSILON * start.abs().max(end.abs()).max_element().max(1.0)
}

fn rounding_3d(point: DVec3) -> DVec3 {
    let horizontal = horizontal_rounding(point.xz());
    DVec3::new(
        horizontal.x,
        point.y.abs().max(1.0) * f64::from(f32::EPSILON),
        horizontal.y,
    )
}

fn segment_exit(
    triangle: &SurfaceTriangle,
    origin: DVec2,
    end: DVec2,
    entry: f64,
    tolerance: f64,
) -> f64 {
    let entry_point = origin.lerp(end, entry);
    let mut exit = 1.0_f64;
    for (corner, edge) in triangle.sides() {
        let beyond = signed_distance(corner, edge, end);
        if beyond < -tolerance {
            let inside = signed_distance(corner, edge, entry_point).max(0.0);
            exit = exit.min(entry + (1.0 - entry) * inside / (inside - beyond));
        }
    }
    exit
}

fn portal_at(portal: PortalEdge, point: DVec2) -> Option<[DVec3; 2]> {
    let [left, right] = portal.outgoing.map(|point| point.xz());
    let (_, along) = funnel::crossing(point, DVec2::ZERO, left, right, 0.0)?;
    Some([portal.outgoing, portal.incoming].map(|[left, right]| left.lerp(right, along)))
}

fn advance(position: &mut DVec3, to: DVec3, budget: &mut f64) -> bool {
    let distance = position.distance(to);
    if distance <= *budget {
        *position = to;
        *budget -= distance;
        true
    } else {
        *position = position.lerp(to, *budget / distance);
        *budget = 0.0;
        false
    }
}

fn midpoint([first, second]: [DVec3; 2]) -> DVec3 {
    first.lerp(second, 0.5)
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
