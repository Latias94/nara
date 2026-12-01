use std::sync::Arc;

use glam::DVec3;
use nara_core::Vec3;
use nara_ecs::Resource;
use polyanya::{Coords, Mesh, Polygon, Vertex};
use rstar::{AABB, PointDistance, RTree, RTreeObject};

use crate::{NavMeshAsset, NavMeshError};

/// Terrain-height waypoints, including the projected start and destination.
#[derive(Clone, Debug, PartialEq)]
pub struct NavPath3d {
    points: Vec<Vec3>,
}

impl NavPath3d {
    #[must_use]
    pub fn points(&self) -> &[Vec3] {
        &self.points
    }
}

/// Any-angle navigation over a cooked 3D mesh. Overlapping floors are resolved by their
/// three-dimensional proximity to the endpoints and only connect through shared portals.
#[derive(Debug, Default, Resource)]
pub struct NavMeshQuery(Option<SurfaceQuery>);

#[derive(Debug)]
struct SurfaceQuery {
    asset: Arc<NavMeshAsset>,
    solver: Mesh,
    surfaces: RTree<SurfaceTriangle>,
}

impl NavMeshQuery {
    pub fn new(asset: Arc<NavMeshAsset>) -> Result<Self, NavMeshError> {
        let mut neighbors = vec![Vec::new(); asset.vertices().len()];
        for (index, triangle) in asset.triangles().iter().enumerate() {
            for &vertex in triangle {
                neighbors[vertex as usize].push(index as u32);
            }
        }
        let vertices = asset
            .vertices()
            .iter()
            .zip(neighbors)
            .map(|(point, neighbors)| {
                Vertex::new(nara_core::Vec2::new(point.x, point.z), neighbors)
            })
            .collect();
        let polygons = asset
            .triangles()
            .iter()
            .map(|triangle| Polygon::new(triangle.to_vec(), false))
            .collect();
        let mut solver = Mesh::new(vertices, polygons)?;
        solver.layers[0].set_heights(asset.vertices().iter().map(|vertex| vertex.y).collect())?;
        solver.reorder_neighbors_ccw_and_fix_corners();
        solver.update_is_one_way();
        // Surface projection already snaps exact endpoints. Keep Polyanya's identity lookup local.
        solver.set_search_steps(1);
        let surfaces = RTree::bulk_load(
            asset
                .triangles()
                .iter()
                .enumerate()
                .map(|(index, triangle)| SurfaceTriangle {
                    index: index as u32,
                    points: triangle.map(|index| asset.vertices()[index as usize].as_dvec3()),
                })
                .collect(),
        );
        Ok(Self(Some(SurfaceQuery {
            asset,
            solver,
            surfaces,
        })))
    }

    #[must_use]
    pub fn mesh(&self) -> Option<&NavMeshAsset> {
        Some(&self.0.as_ref()?.asset)
    }

    /// Projects onto the nearest triangle in 3D if it is within `max_distance` scene units.
    #[must_use]
    pub fn project(&self, point: Vec3, max_distance: f32) -> Option<Vec3> {
        self.0
            .as_ref()?
            .project(point, max_distance)
            .map(|point| point.position)
    }

    /// Finds an any-angle route over the connected surface. Both endpoints can snap by at most
    /// `max_snap_distance`. A successfully found route always ends at the projected destination.
    #[must_use]
    pub fn find_path(&self, start: Vec3, goal: Vec3, max_snap_distance: f32) -> Option<NavPath3d> {
        let surface = self.0.as_ref()?;
        let start = surface.project(start, max_snap_distance)?;
        let goal = surface.project(goal, max_snap_distance)?;
        if start.triangle == goal.triangle {
            return Some(NavPath3d {
                points: vec![start.position, goal.position],
            });
        }
        let path = surface
            .solver
            .path(surface.coords(start)?, surface.coords(goal)?)?;
        let mut points = path.path_with_height(start.position, goal.position, &surface.solver)?;
        if points.iter().any(|point| !point.is_finite()) {
            return None;
        }
        points.insert(0, start.position);
        points.dedup();
        Some(NavPath3d { points })
    }
}

#[derive(Clone, Copy)]
struct Projection {
    position: Vec3,
    triangle: u32,
}

impl SurfaceQuery {
    fn project(&self, point: Vec3, max_distance: f32) -> Option<Projection> {
        if !point.is_finite() || !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let limit = f64::from(max_distance).powi(2);
        let point = point.as_dvec3();
        let mut surfaces = self
            .surfaces
            .nearest_neighbor_iter_with_distance_2(point.to_array());
        let (first, distance) = surfaces.next()?;
        if distance > limit {
            return None;
        }
        let surface = surfaces
            .take_while(|(_, candidate)| *candidate <= distance)
            .map(|(surface, _)| surface)
            .chain([first])
            .min_by_key(|surface| surface.index)?;
        Some(Projection {
            position: surface.closest(point).as_vec3(),
            triangle: surface.index,
        })
    }

    fn coords(&self, point: Projection) -> Option<Coords> {
        let on_triangle = |position: Vec3| {
            self.solver
                .get_closest_points(position)
                .into_iter()
                .find(|coordinate| coordinate.polygon() == point.triangle)
        };
        on_triangle(point.position).or_else(|| {
            // f64 projection rounded to scene coordinates can land just outside a shared edge.
            let triangle = self.asset.triangles()[point.triangle as usize];
            let [a, b, c] = triangle.map(|index| self.asset.vertices()[index as usize]);
            on_triangle(point.position.lerp((a + b + c) / 3.0, 0.0001))
        })
    }
}

#[derive(Debug)]
struct SurfaceTriangle {
    index: u32,
    points: [DVec3; 3],
}

impl SurfaceTriangle {
    fn closest(&self, point: DVec3) -> DVec3 {
        let [a, b, c] = self.points;
        let ab = b - a;
        let ac = c - a;
        let normal = ab.cross(ac);
        let denominator = normal.length_squared();
        let offset = point - a;
        let u = offset.cross(ac).dot(normal) / denominator;
        let v = ab.cross(offset).dot(normal) / denominator;
        if u >= 0.0 && v >= 0.0 && u + v <= 1.0 {
            return a + ab * u + ac * v;
        }
        let on_edge = |first: DVec3, second: DVec3| {
            let direction = second - first;
            first
                + direction
                    * ((point - first).dot(direction) / direction.length_squared()).clamp(0.0, 1.0)
        };
        let [ab, bc, ca] = [on_edge(a, b), on_edge(b, c), on_edge(c, a)];
        let closest = |left: DVec3, right: DVec3| {
            if left.distance_squared(point) <= right.distance_squared(point) {
                left
            } else {
                right
            }
        };
        closest(closest(ab, bc), ca)
    }
}

impl RTreeObject for SurfaceTriangle {
    type Envelope = AABB<[f64; 3]>;

    fn envelope(&self) -> Self::Envelope {
        let [a, b, c] = self.points;
        AABB::from_corners(a.min(b).min(c).to_array(), a.max(b).max(c).to_array())
    }
}

impl PointDistance for SurfaceTriangle {
    fn distance_2(&self, point: &[f64; 3]) -> f64 {
        let point = DVec3::from_array(*point);
        self.closest(point).distance_squared(point)
    }
}

#[cfg(test)]
mod tests;
