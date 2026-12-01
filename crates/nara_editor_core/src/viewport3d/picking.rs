use nara_core::{Aabb3d, Affine3A, EntityUuid, Ray3d, Vec3};

use super::{PanelPoint, ViewportCamera3D, bounds_corners, intersect_view_depth};

#[cfg(test)]
mod tests;

/// Selectable bounds in world space, or local bounds with an invertible affine world transform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickCandidate3D {
    entity: EntityUuid,
    bounds: Aabb3d,
    world_from_local: Affine3A,
}

impl PickCandidate3D {
    #[must_use]
    pub const fn from_world_aabb(entity: EntityUuid, bounds: Aabb3d) -> Self {
        Self {
            entity,
            bounds,
            world_from_local: Affine3A::IDENTITY,
        }
    }

    /// Builds an oriented box, retaining nonuniform scale, reflection, and parent shear.
    #[must_use]
    pub fn new(entity: EntityUuid, bounds: Aabb3d, world_from_local: Affine3A) -> Option<Self> {
        bounds.transformed(world_from_local)?;
        let linear = world_from_local.as_daffine3().matrix3;
        if linear.determinant() == 0.0 || !linear.inverse().is_finite() {
            return None;
        }
        Some(Self {
            entity,
            bounds,
            world_from_local,
        })
    }

    #[must_use]
    pub const fn entity(self) -> EntityUuid {
        self.entity
    }

    fn ray_entry(self, origin: [f64; 3], direction: [f64; 3]) -> Option<f64> {
        let mut entry = 0.0_f64;
        let mut exit = f64::INFINITY;
        for axis in 0..3 {
            let min = f64::from(self.bounds.min()[axis]);
            let max = f64::from(self.bounds.max()[axis]);
            let start = origin[axis];
            let speed = direction[axis];
            if speed == 0.0 {
                if start < min || start > max {
                    return None;
                }
                continue;
            }
            let t0 = (min - start) / speed;
            let t1 = (max - start) / speed;
            entry = entry.max(t0.min(t1));
            exit = exit.min(t0.max(t1));
            if entry > exit {
                return None;
            }
        }
        Some(entry.abs())
    }

    fn intersects_marquee(self, camera: ViewportCamera3D, marquee: [[f64; 2]; 2]) -> bool {
        let transform = self.world_from_local.as_daffine3();
        let corners = bounds_corners(self.bounds).map(|point| {
            let world = transform.transform_point3(point.as_dvec3());
            camera.world_to_view_f64(world.to_array())
        });
        let mut projected = [[0.0; 2]; 32];
        let mut len = 0;
        let mut add = |view| {
            if let Some(point) = camera.project_view_f64(view) {
                projected[len] = point;
                len += 1;
            }
        };
        for corner in corners {
            if camera.contains_depth(corner[2]) {
                add(corner);
            }
        }
        let (near, far) = camera.depth_range();
        // Clipping a convex box introduces vertices only where one of its twelve edges crosses
        // a depth plane. Perspective still maps the clipped volume to a convex polygon.
        for (index, start) in corners.into_iter().enumerate() {
            for bit in [1, 2, 4].into_iter().filter(|&bit| index & bit == 0) {
                let end = corners[index | bit];
                let first = start[2].min(end[2]);
                let last = start[2].max(end[2]);
                for depth in [Some(near), far].into_iter().flatten() {
                    if first < depth && depth < last {
                        add(intersect_view_depth(start, end, depth));
                    }
                }
            }
        }
        polygon_intersects_rect(&mut projected[..len], marquee)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PickHit3D {
    pub entity: EntityUuid,
    /// World-space distance from the ray origin. A ray starting inside the bounds hits at zero.
    pub distance: f32,
    pub position: Vec3,
}

/// Picks the nearest candidate intersecting the forward ray, breaking exact ties by entity UUID.
#[must_use]
pub fn pick_ray_3d<'a>(
    ray: Ray3d,
    candidates: impl IntoIterator<Item = &'a PickCandidate3D>,
) -> Option<PickHit3D> {
    let origin = ray.origin().as_dvec3();
    let direction = ray.direction().as_dvec3().normalize();
    let (distance, entity) = candidates
        .into_iter()
        .filter_map(|candidate| {
            let world = candidate.world_from_local.as_daffine3();
            let local = world.matrix3.inverse();
            let local_origin = local * (origin - world.translation);
            // Retain the world ray's parameter through nonuniform scale.
            let local_direction = local * direction;
            let distance =
                candidate.ray_entry(local_origin.to_array(), local_direction.to_array())?;
            Some((distance, candidate.entity))
        })
        .min_by(|(a, id_a), (b, id_b)| a.total_cmp(b).then_with(|| id_a.cmp(id_b)))?;
    let position = (origin + direction * distance).as_vec3();
    let distance = distance as f32;
    (position.is_finite() && distance.is_finite()).then_some(PickHit3D {
        entity,
        distance,
        position,
    })
}

/// Selects bounds intersecting the pane-clipped marquee, with either corner supplied first.
/// The result is sorted by UUID. Bounds crossing the near or far plane are clipped before
/// testing their projected silhouette.
#[must_use]
pub fn pick_box_3d<'a>(
    camera: ViewportCamera3D,
    min: PanelPoint,
    max: PanelPoint,
    candidates: impl IntoIterator<Item = &'a PickCandidate3D>,
) -> Vec<EntityUuid> {
    if !min.0.is_finite() || !max.0.is_finite() {
        return Vec::new();
    }
    let [x0, y0] = min.0.as_dvec2().to_array();
    let [x1, y1] = max.0.as_dvec2().to_array();
    let [width, height] = camera.panel_size().as_vec2().as_dvec2().to_array();
    let lower = [x0.min(x1).max(0.0), y0.min(y1).max(0.0)];
    let upper = [x0.max(x1).min(width), y0.max(y1).min(height)];
    if lower[0] > upper[0] || lower[1] > upper[1] {
        return Vec::new();
    }
    let mut hits: Vec<_> = candidates
        .into_iter()
        .filter(|candidate| candidate.intersects_marquee(camera, [lower, upper]))
        .map(|candidate| candidate.entity)
        .collect();
    hits.sort_unstable();
    hits.dedup();
    hits
}

fn polygon_intersects_rect(points: &mut [[f64; 2]], [min, max]: [[f64; 2]; 2]) -> bool {
    if points.is_empty() {
        return false;
    }
    let in_axis = |point: [f64; 2], axis| min[axis] <= point[axis] && point[axis] <= max[axis];
    if points
        .iter()
        .any(|&point| in_axis(point, 0) && in_axis(point, 1))
    {
        return true;
    }
    // The marquee's axes give a cheap separating-axis check before building the hull.
    if (0..2).any(|axis| {
        points.iter().all(|p| p[axis] < min[axis]) || points.iter().all(|p| p[axis] > max[axis])
    }) {
        return false;
    }
    points.sort_unstable_by(|a, b| a[0].total_cmp(&b[0]).then_with(|| a[1].total_cmp(&b[1])));
    let mut hull = [[0.0; 2]; 64];
    let mut end = 0;
    for reverse in [false, true] {
        let start = end;
        let mut previous = None;
        for index in 0..points.len() {
            let index = if reverse {
                points.len() - 1 - index
            } else {
                index
            };
            let next = points[index];
            if previous == Some(next) {
                continue;
            }
            previous = Some(next);
            while end >= start + 2 && turn(hull[end - 2], hull[end - 1], next) <= 0.0 {
                end -= 1;
            }
            hull[end] = next;
            end += 1;
        }
        end -= 1;
    }
    if end < 2 {
        return false;
    }
    let rect = [min, [max[0], min[1]], max, [min[0], max[1]]];
    // The hull's edge normals are the remaining separating axes. A segment hull has
    // opposing edges and uses both sides of its line.
    (0..end).all(|index| {
        let from = hull[index];
        let to = hull[(index + 1) % end];
        rect.into_iter().any(|point| turn(from, to, point) >= 0.0)
    })
}

fn turn([ax, ay]: [f64; 2], [bx, by]: [f64; 2], [cx, cy]: [f64; 2]) -> f64 {
    (bx - ax) * (cy - ay) - (by - ay) * (cx - ax)
}
