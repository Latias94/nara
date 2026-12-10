use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use glam::{DVec2, DVec3, Vec3Swizzles};
use nara_core::Vec3;

use crate::{
    NavAreaId, NavPath3d, NavQueryFilter, NavReachability,
    query::{
        SearchQueue, SurfaceTriangle,
        funnel::{self, PortalEdge},
        signed_distance,
    },
};

use super::{
    NavTileCoord, NavTileRevision, TiledNavMesh3d,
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

#[derive(Clone, Copy)]
struct Projection {
    position: DVec3,
    face: FaceId,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum Arrival {
    Start,
    Goal,
    Portal(PortalId),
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
        self.project(point, max_distance, filter, true)
            .map(|point| point.position.as_vec3())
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
        let start = self.project(start, max_snap_distance, filter, false)?;
        let goal = self.project(goal, max_snap_distance, filter, false)?;
        if !self.walkable(start.face, filter) || !self.walkable(goal.face, filter) {
            return None;
        }
        let costs = std::array::from_fn(|area| {
            self.minimum_area_costs[area]
                .first_key_value()
                .map_or(f32::INFINITY, |(&bits, _)| f32::from_bits(bits))
        });
        let minimum = filter.minimum_cost(&costs);
        let estimate = |point: DVec3| minimum * point.distance(goal.position);

        if self.cost(start.face, filter) == minimum && self.cost(goal.face, filter) == minimum {
            let trace = self.trace(start, goal.position.xz(), filter, Some(goal.face));
            if let Some(corridor) = trace.corridor
                && corridor
                    .iter()
                    .all(|&id| self.cost(self.portal(id).to, filter) == minimum)
            {
                let path = self.make_path(start, goal, corridor);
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
                    let ids = queue.trace_between(arrival, Arrival::Start, Arrival::Goal);
                    let corridor = ids.into_iter().filter_map(|arrival| match arrival {
                        Arrival::Portal(id) => Some(id),
                        _ => None,
                    });
                    return Some(self.make_path(start, goal, corridor));
                }
                Arrival::Portal(id) => {
                    let portal = self.portal(id);
                    Projection {
                        position: midpoint(portal.incoming),
                        face: portal.to,
                    }
                }
            };
            let area_cost = self.cost(face, filter);
            if face == goal.face {
                queue.offer(
                    Arrival::Goal,
                    cost + position.distance(goal.position) * area_cost,
                    0.0,
                    arrival,
                );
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

    #[must_use]
    pub fn reachability(&self, start: Vec3, goal: Vec3, max_snap_distance: f32) -> NavReachability {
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
        let result = self.trace(origin, end.as_dvec3().xz(), filter, None);
        if result.fraction == 1.0 {
            TiledNavRaycastOutcome::Clear
        } else {
            TiledNavRaycastOutcome::Hit(TiledNavRaycastHit {
                point: result.hit.position.as_vec3(),
                t: result.fraction as f32,
                tile: result.hit.face.tile,
                triangle: result.hit.face.triangle,
            })
        }
    }

    pub(crate) fn constrain_step(
        &self,
        start: Vec3,
        end: DVec2,
        filter: &NavQueryFilter,
    ) -> Option<Vec3> {
        let origin = self.vertical_projection(start.as_dvec3(), filter)?;
        Some(self.trace(origin, end, filter, None).hit.position.as_vec3())
    }

    fn project(
        &self,
        point: Vec3,
        distance: f32,
        filter: &NavQueryFilter,
        allowed_only: bool,
    ) -> Option<Projection> {
        if !point.is_finite() || !distance.is_finite() || distance < 0.0 {
            return None;
        }
        let world = point.as_dvec3();
        let radius = DVec2::splat(f64::from(distance));
        let range = self
            .config
            .overlapping(world.xz() - radius, world.xz() + radius)?;
        self.best_projection(world, range, filter, |coord| {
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

    fn vertical_projection(&self, point: DVec3, filter: &NavQueryFilter) -> Option<Projection> {
        let tolerance =
            DVec2::splat(f64::from(f32::EPSILON) * point.xz().abs().max_element().max(1.0));
        let range = self
            .config
            .overlapping(point.xz() - tolerance, point.xz() + tolerance)?;
        self.best_projection(point, range, filter, |coord| {
            self.tile(coord)?
                .mesh
                .surface_index()
                .vertical_projection(point, |id| {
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
        let mut visit = |tile| {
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
        };
        if range.len() <= self.tiles.len() as u64 {
            range.iter().for_each(visit);
        } else {
            for &coord in self.tiles.keys().filter(|&&coord| range.contains(coord)) {
                visit(coord);
            }
        }
        best.map(|(_, point)| point)
    }

    fn walkable(&self, face: FaceId, filter: &NavQueryFilter) -> bool {
        filter.area_mask.contains(self.area(face))
    }

    fn area(&self, face: FaceId) -> NavAreaId {
        self.tiles[&face.tile].mesh.triangle_areas()[face.triangle as usize]
    }

    fn cost(&self, face: FaceId, filter: &NavQueryFilter) -> f64 {
        filter.cost(self.area(face), self.tiles[&face.tile].mesh.area_costs())
    }

    fn portal(&self, id: PortalId) -> Portal {
        self.tiles[&id.tile].portal(id)
    }

    fn make_path(
        &self,
        start: Projection,
        goal: Projection,
        ids: impl IntoIterator<Item = PortalId>,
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
        let portals: Vec<_> = ids
            .into_iter()
            .map(|id| {
                let Portal {
                    to,
                    outgoing,
                    incoming,
                } = self.portal(id);
                stamp(to.tile);
                PortalEdge { outgoing, incoming }
            })
            .collect();
        let points = funnel::pull(&portals, start.position, goal.position);
        NavPath3d::tiled(points, Arc::clone(&self.identity), stamps)
    }

    fn trace(
        &self,
        start: Projection,
        end: DVec2,
        filter: &NavQueryFilter,
        goal: Option<FaceId>,
    ) -> Trace {
        let origin = start.position.xz();
        let direction = end - origin;
        let tolerance = 64.0 * f64::EPSILON * origin.abs().max(end.abs()).max_element().max(1.0);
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
            let triangle = SurfaceTriangle::new(&self.tiles[&face.tile].mesh, face.triangle);
            let entry_point = origin.lerp(end, entry);
            let mut exit = 1.0_f64;
            for (corner, edge) in triangle.sides() {
                let beyond = signed_distance(corner, edge, end);
                if beyond < -tolerance {
                    let inside = signed_distance(corner, edge, entry_point).max(0.0);
                    exit = exit.min(entry + (1.0 - entry) * inside / (inside - beyond));
                }
            }
            if exit > result.fraction {
                result.fraction = exit;
                result.hit = Projection {
                    position: triangle.surface_point(origin.lerp(end, exit)),
                    face,
                };
            }
            if exit == 1.0 && goal.is_none_or(|goal| face == goal) {
                if goal.is_some() {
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

fn midpoint([first, second]: [DVec3; 2]) -> DVec3 {
    first.lerp(second, 0.5)
}
