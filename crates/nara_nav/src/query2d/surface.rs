use std::collections::HashSet;

use glam::DVec2;
use nara_core::Vec2;
use rstar::{AABB, PointDistance, RTree, RTreeObject};

use crate::{NavMesh2dAsset, NavQueryFilter};

use super::NavMesh2dQuery;

/// The first boundary of a walkable XY surface along a ray segment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavRaycastHit2d {
    pub point: Vec2,
    pub t: f32,
    pub triangle: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NavRaycastOutcome2d {
    NoSurface,
    Clear,
    Hit(NavRaycastHit2d),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Projection {
    pub(crate) position: DVec2,
    pub(crate) triangle: u32,
}

#[derive(Debug)]
pub(crate) struct SurfaceIndex(RTree<Triangle>);

impl SurfaceIndex {
    pub(crate) fn new(asset: &NavMesh2dAsset) -> Self {
        Self(RTree::bulk_load(
            (0..asset.triangles().len() as u32)
                .map(|id| Triangle::new(asset, id))
                .collect(),
        ))
    }

    pub(crate) fn project(
        &self,
        point: Vec2,
        max_distance: f32,
        preference: impl Fn(u32) -> Option<bool>,
    ) -> Option<Projection> {
        let triangle = self.nearest(point.as_dvec2(), max_distance, preference)?;
        Some(Projection {
            position: triangle.closest(point.as_dvec2()),
            triangle: triangle.id,
        })
    }

    pub(crate) fn project_anchor(
        &self,
        point: Vec2,
        max_distance: f32,
    ) -> Option<(Projection, AnchorFeature)> {
        let triangle = self.nearest(point.as_dvec2(), max_distance, |_| Some(true))?;
        let (position, feature) = triangle.closest_feature(point.as_dvec2());
        Some((
            Projection {
                position,
                triangle: triangle.id,
            },
            feature,
        ))
    }

    fn nearest(
        &self,
        point: DVec2,
        max_distance: f32,
        preference: impl Fn(u32) -> Option<bool>,
    ) -> Option<&Triangle> {
        if !point.is_finite() || max_distance.is_nan() || max_distance < 0.0 {
            return None;
        }
        let mut limit = f64::from(max_distance).powi(2);
        let mut best = None;
        for (triangle, distance) in self
            .0
            .nearest_neighbor_iter_with_distance_2(point.to_array())
        {
            if distance > limit {
                break;
            }
            if let Some(preferred) = preference(triangle.id) {
                let rank = (distance, !preferred, triangle.id);
                if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                    best = Some((rank, triangle));
                    limit = distance;
                }
            }
        }
        best.map(|(_, triangle)| triangle)
    }

    pub(super) fn containing(&self, point: Vec2, walkable: impl Fn(u32) -> bool) -> Option<u32> {
        if !point.is_finite() {
            return None;
        }
        let point = point.as_dvec2();
        self.0
            .locate_in_envelope_intersecting(AABB::from_point(point.to_array()))
            .filter(|triangle| walkable(triangle.id) && triangle.contains(point))
            .map(|triangle| triangle.id)
            .min()
    }
}

pub(crate) enum AnchorFeature {
    Face,
    Edge(usize),
    Vertex(usize),
}

#[derive(Debug)]
pub(super) struct Triangle {
    id: u32,
    points: [DVec2; 3],
}

impl Triangle {
    pub(super) fn new(asset: &NavMesh2dAsset, id: u32) -> Self {
        Self {
            id,
            points: asset.triangles()[id as usize].map(|index| asset.vertex(index)),
        }
    }

    fn sides(&self) -> [[DVec2; 2]; 3] {
        let [a, b, c] = self.points;
        [[a, b], [b, c], [c, a]]
    }

    fn contains(&self, point: DVec2) -> bool {
        self.sides()
            .into_iter()
            .all(|[a, b]| orient(a, b, point) >= 0.0)
    }

    pub(super) fn closest(&self, point: DVec2) -> DVec2 {
        self.closest_feature(point).0
    }

    fn closest_feature(&self, point: DVec2) -> (DVec2, AnchorFeature) {
        use AnchorFeature::{Edge, Face, Vertex};
        if let Some(vertex) = self.points.iter().position(|&v| v == point) {
            return (point, Vertex(vertex));
        }
        let sides = self.sides();
        let distances = sides.map(|[a, b]| orient(a, b, point));
        if distances.iter().all(|&distance| distance >= 0.0) {
            return (
                point,
                distances
                    .iter()
                    .position(|&distance| distance == 0.0)
                    .map_or(Face, Edge),
            );
        }
        let [ab, bc, ca] = std::array::from_fn(|side| {
            let [a, b] = sides[side];
            let direction = b - a;
            let t = (point - a).dot(direction) / direction.length_squared();
            if t <= 0.0 {
                (a, Vertex(side))
            } else if t >= 1.0 {
                (b, Vertex((side + 1) % 3))
            } else {
                (a + direction * t, Edge(side))
            }
        });
        let closest = |first: (DVec2, AnchorFeature), second: (DVec2, AnchorFeature)| {
            if first.0.distance_squared(point) <= second.0.distance_squared(point) {
                first
            } else {
                second
            }
        };
        closest(closest(ab, bc), ca)
    }
}

/// Orientation with an exact sign for the coordinates used by the mesh and its rays.
/// Near collinearity, sum the six signed products and their roundoff as an expansion.
pub(crate) fn orient(a: DVec2, b: DVec2, c: DVec2) -> f64 {
    let ac = a - c;
    let bc = b - c;
    let left = ac.x * bc.y;
    let right = ac.y * bc.x;
    let det = left - right;
    if det.abs() > 4.0 * f64::EPSILON * (left.abs() + right.abs()) {
        return det;
    }
    let mut terms = [0.0; 12];
    let mut len = 0;
    for (a, b) in [(a, b), (b, c), (c, a)] {
        for (x, y) in [(a.x, b.y), (-a.y, b.x)] {
            let product = x * y;
            for mut value in [x.mul_add(y, -product), product] {
                if value == 0.0 {
                    continue;
                }
                let mut next = 0;
                for index in 0..len {
                    let term = terms[index];
                    let sum = value + term;
                    let virtual_term = sum - value;
                    let tail = (value - (sum - virtual_term)) + (term - virtual_term);
                    if tail != 0.0 {
                        terms[next] = tail;
                        next += 1;
                    }
                    value = sum;
                }
                terms[next] = value;
                len = next + 1;
            }
        }
    }
    terms[..len].iter().sum()
}

impl RTreeObject for Triangle {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        let [a, b, c] = self.points;
        AABB::from_corners(a.min(b).min(c).to_array(), a.max(b).max(c).to_array())
    }
}

impl PointDistance for Triangle {
    fn distance_2(&self, point: &[f64; 2]) -> f64 {
        let point = DVec2::from_array(*point);
        self.closest(point).distance_squared(point)
    }
}

// A waypoint published as Vec2 can round just outside its incident triangle.
fn publish_tolerance(point: DVec2) -> DVec2 {
    point.abs().max(DVec2::splat(f64::from(f32::MIN_POSITIVE))) * f64::from(f32::EPSILON)
}

impl NavMesh2dQuery {
    /// Returns the first wall hit. Use [`Self::raycast_outcome`] to distinguish a clear trace
    /// from a trace whose start has no walkable surface.
    #[must_use]
    pub fn raycast(
        &self,
        start: Vec2,
        end: Vec2,
        filter: &NavQueryFilter,
    ) -> Option<NavRaycastHit2d> {
        match self.raycast_outcome(start, end, filter) {
            NavRaycastOutcome2d::Hit(hit) => Some(hit),
            _ => None,
        }
    }

    /// Traces through open triangle portals. Off-mesh links are never followed by a ray.
    #[must_use]
    pub fn raycast_outcome(
        &self,
        start: Vec2,
        end: Vec2,
        filter: &NavQueryFilter,
    ) -> NavRaycastOutcome2d {
        let Some(mesh) = self.mesh().filter(|_| end.is_finite()) else {
            return NavRaycastOutcome2d::NoSurface;
        };
        let Some(triangle) = mesh
            .surface_index()
            .containing(start, |id| walkable(mesh, id, filter))
        else {
            return NavRaycastOutcome2d::NoSurface;
        };
        match trace(
            mesh,
            Projection {
                position: start.as_dvec2(),
                triangle,
            },
            end.as_dvec2(),
            filter,
        ) {
            None => NavRaycastOutcome2d::Clear,
            Some((t, hit)) => NavRaycastOutcome2d::Hit(NavRaycastHit2d {
                point: hit.position.as_vec2(),
                t: t as f32,
                triangle: hit.triangle,
            }),
        }
    }

    pub(crate) fn constrain_step(
        &self,
        start: DVec2,
        end: DVec2,
        filter: &NavQueryFilter,
    ) -> Option<(DVec2, bool)> {
        let mesh = self.mesh()?;
        let start = published_projection(mesh, start, filter)?;
        Some(trace(mesh, start, end, filter).map_or((end, false), |(_, hit)| (hit.position, true)))
    }
}

pub(super) fn published_projection(
    mesh: &NavMesh2dAsset,
    point: DVec2,
    filter: &NavQueryFilter,
) -> Option<Projection> {
    let tolerance = publish_tolerance(point);
    let triangle = mesh
        .surface_index()
        .nearest(point, tolerance.length() as f32, |id| {
            walkable(mesh, id, filter).then_some(true)
        })?;
    let position = triangle.closest(point);
    (position - point)
        .abs()
        .cmple(tolerance)
        .all()
        .then_some(Projection {
            position,
            triangle: triangle.id,
        })
}

pub(super) fn segment_is_open(
    mesh: &NavMesh2dAsset,
    start: DVec2,
    end: DVec2,
    filter: &NavQueryFilter,
) -> bool {
    let Some(start) = published_projection(mesh, start, filter) else {
        return false;
    };
    trace(mesh, start, end, filter).is_none_or(|(_, hit)| {
        // At grazing angles the ray can exit far from an endpoint that only rounded
        // one ULP outside the last reachable triangle. Measure against the face.
        let closest = Triangle::new(mesh, hit.triangle).closest(end);
        let Some(projected) = published_projection(mesh, end, filter) else {
            return false;
        };
        projected.position != end
            && mesh.component_id(projected.triangle) == mesh.component_id(hit.triangle)
            && (closest - end).abs().cmple(publish_tolerance(end)).all()
            && trace(mesh, start, projected.position, filter).is_none()
    })
}

pub(super) fn walkable(mesh: &NavMesh2dAsset, id: u32, filter: &NavQueryFilter) -> bool {
    filter
        .area_mask
        .contains(mesh.triangle_areas()[id as usize])
}

struct Exit {
    side: usize,
    vertex: Option<usize>,
    time: f64,
    point: DVec2,
}

impl Exit {
    fn on_side(&self, side: usize) -> bool {
        self.side == side
            || self
                .vertex
                .is_some_and(|vertex| side == vertex || (side + 1) % 3 == vertex)
    }
}

fn edge_exit(
    side: usize,
    [a, b]: [DVec2; 2],
    origin: DVec2,
    end: DVec2,
    beyond: f64,
) -> Option<Exit> {
    if beyond >= 0.0 {
        return None;
    }
    let inside = orient(a, b, origin);
    if inside < 0.0 {
        return None;
    }
    let a_side = orient(origin, end, a);
    let b_side = orient(origin, end, b);
    // A hit on the supporting line is an exit only if the finite edge straddles the ray.
    if (a_side > 0.0 && b_side > 0.0) || (a_side < 0.0 && b_side < 0.0) {
        return None;
    }
    let (point, vertex) = if a_side == 0.0 {
        (a, Some(side))
    } else if b_side == 0.0 {
        (b, Some((side + 1) % 3))
    } else {
        let (da, db) = (a_side.abs(), b_side.abs());
        // Interpolate from the nearer vertex so near-endpoint hits keep the small offset.
        let point = if da < db {
            a + (b - a) * (da / (da + db))
        } else {
            b + (a - b) * (db / (da + db))
        };
        (point, None)
    };
    Some(Exit {
        side,
        vertex,
        time: inside / (inside - beyond),
        point,
    })
}

fn trace(
    mesh: &NavMesh2dAsset,
    start: Projection,
    end: DVec2,
    filter: &NavQueryFilter,
) -> Option<(f64, Projection)> {
    let origin = start.position;
    let direction = end - origin;
    let axis = usize::from(direction.y.abs() > direction.x.abs());
    let along = |point: DVec2| point[axis] * direction[axis].signum();
    if Triangle::new(mesh, start.triangle)
        .sides()
        .iter()
        .all(|&[a, b]| orient(a, b, end) >= 0.)
    {
        return None;
    }
    let mut pending = vec![start.triangle];
    let mut visited = HashSet::new();
    let mut furthest = (0.0, start);
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        let sides = Triangle::new(mesh, id).sides();
        let end_sides = sides.map(|[a, b]| orient(a, b, end));
        if end_sides.iter().all(|&side| side >= 0.0) {
            return None;
        }
        let Some(exit) = sides
            .into_iter()
            .zip(end_sides)
            .enumerate()
            .filter_map(|(side, (edge, beyond))| edge_exit(side, edge, origin, end, beyond))
            .min_by(|a, b| a.time.total_cmp(&b.time))
        else {
            continue;
        };
        let advance = along(exit.point).total_cmp(&along(furthest.1.position));
        if advance.is_gt() || (advance.is_eq() && id < furthest.1.triangle) {
            furthest = (
                exit.time,
                Projection {
                    position: exit.point,
                    triangle: id,
                },
            );
        }
        // A vertex tie permits zero-length steps through adjacent faces around that vertex.
        for (side, portal) in mesh.portals(id).iter().enumerate().rev() {
            if let Some(other) = portal.map(|edge| (edge / 3) as u32)
                && exit.on_side(side)
                && walkable(mesh, other, filter)
            {
                pending.push(other);
            }
        }
    }
    Some(furthest)
}
