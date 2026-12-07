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
        if !point.is_finite() || max_distance.is_nan() || max_distance < 0.0 {
            return None;
        }
        let point = point.as_dvec2();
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
        best.map(|(_, triangle)| Projection {
            position: triangle.closest(point),
            triangle: triangle.id,
        })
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

#[derive(Debug)]
pub(super) struct Triangle {
    id: u32,
    points: [DVec2; 3],
}

impl Triangle {
    pub(super) fn new(asset: &NavMesh2dAsset, id: u32) -> Self {
        Self {
            id,
            points: asset.triangles()[id as usize]
                .map(|index| asset.vertices()[index as usize].as_dvec2()),
        }
    }

    fn sides(&self) -> [(DVec2, DVec2); 3] {
        let [a, b, c] = self.points;
        [(a, b - a), (b, c - b), (c, a - c)]
    }

    fn contains(&self, point: DVec2) -> bool {
        self.sides()
            .into_iter()
            .all(|(a, edge)| edge.perp_dot(point - a) >= 0.0)
    }

    pub(super) fn closest(&self, point: DVec2) -> DVec2 {
        if self.contains(point) {
            return point;
        }
        let [a, b, c] = self.sides().map(|(a, edge)| {
            a + edge * ((point - a).dot(edge) / edge.length_squared()).clamp(0.0, 1.0)
        });
        let closest = |first: DVec2, second: DVec2| {
            if first.distance_squared(point) <= second.distance_squared(point) {
                first
            } else {
                second
            }
        };
        closest(closest(a, b), c)
    }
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
        let (t, hit) = trace(
            mesh,
            Projection {
                position: start.as_dvec2(),
                triangle,
            },
            end.as_dvec2(),
            filter,
        );
        if t == 1.0 {
            NavRaycastOutcome2d::Clear
        } else {
            NavRaycastOutcome2d::Hit(NavRaycastHit2d {
                point: hit.position.as_vec2(),
                t: t as f32,
                triangle: hit.triangle,
            })
        }
    }

    pub(crate) fn constrain_step(
        &self,
        start: Vec2,
        end: DVec2,
        filter: &NavQueryFilter,
    ) -> Option<Vec2> {
        let mesh = self.mesh()?;
        // A waypoint published as Vec2 can round just outside its incident triangle.
        let tolerance = start.abs().max_element().max(f32::MIN_POSITIVE) * f32::EPSILON;
        let start = mesh.surface_index().project(start, tolerance, |id| {
            walkable(mesh, id, filter).then_some(true)
        })?;
        Some(trace(mesh, start, end, filter).1.position.as_vec2())
    }
}

pub(super) fn walkable(mesh: &NavMesh2dAsset, id: u32, filter: &NavQueryFilter) -> bool {
    filter
        .area_mask
        .contains(mesh.triangle_areas()[id as usize])
}

fn trace(
    mesh: &NavMesh2dAsset,
    start: Projection,
    end: DVec2,
    filter: &NavQueryFilter,
) -> (f64, Projection) {
    let origin = start.position;
    let direction = end - origin;
    let mut pending = vec![(0.0, start.triangle)];
    let mut visited = HashSet::new();
    let mut furthest = (0.0, start);
    while let Some((enter, id)) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        let sides = Triangle::new(mesh, id).sides();
        let entry = origin + direction * enter;
        let mut exit = 1.0_f64;
        for (a, edge) in sides {
            let beyond = edge.perp_dot(end - a);
            if beyond < 0.0 {
                let inside = edge.perp_dot(entry - a).max(0.0);
                exit = exit.min(enter + (1.0 - enter) * inside / (inside - beyond));
            }
        }
        let traveled = direction * exit;
        let position = if exit == 1.0 { end } else { origin + traveled };
        if exit > furthest.0 || (exit == furthest.0 && id < furthest.1.triangle) {
            furthest = (
                exit,
                Projection {
                    position,
                    triangle: id,
                },
            );
        }
        if exit == 1.0 {
            break;
        }
        // Visit every adjacent face incident at a vertex hit, including zero-length steps.
        for ((a, edge), portal) in sides.into_iter().zip(mesh.portals(id)).rev() {
            let Some(other) = portal.map(|edge| (edge / 3) as u32) else {
                continue;
            };
            let scale = origin
                .abs()
                .max(traveled.abs())
                .max(a.abs())
                .max(edge.abs())
                .max_element();
            let tolerance = 16.0 * f64::EPSILON * edge.length() * scale;
            if edge.perp_dot(position - a).abs() <= tolerance && walkable(mesh, other, filter) {
                pending.push((exit, other));
            }
        }
    }
    furthest
}
