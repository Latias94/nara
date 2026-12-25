use crate::viewport_common::marquee::{pick_box, polygon_intersects_rect};
use nara_core::{Aabb3d, Affine3A, EntityUuid, Ray3d, Vec3};
use std::sync::Arc;

use super::{PanelPoint, ViewportCamera3D, bounds_corners, intersect_view_depth};

/// Selectable bounds in world space, or local bounds with an invertible affine world transform.
#[derive(Debug, Clone, PartialEq)]
pub struct PickCandidate3D {
    entity: EntityUuid,
    bounds: Aabb3d,
    world_from_local: Affine3A,
    sprite_quad: Option<nara_render_data_3d::Sprite3dPickQuad>,
    triangles: Option<Arc<[[Vec3; 3]]>>,
}

impl PickCandidate3D {
    #[must_use]
    pub const fn from_world_aabb(entity: EntityUuid, bounds: Aabb3d) -> Self {
        Self {
            entity,
            bounds,
            world_from_local: Affine3A::IDENTITY,
            sprite_quad: None,
            triangles: None,
        }
    }

    /// Marquee selection uses the bounds of all four corners. Rays test the textured card.
    #[must_use]
    pub fn from_sprite_3d_quad(
        entity: EntityUuid,
        quad: nara_render_data_3d::Sprite3dPickQuad,
    ) -> Option<Self> {
        let (c, r, u) = (quad.center, quad.right_half, quad.up_half);
        let bounds = Aabb3d::from_points([c - r - u, c + r - u, c + r + u, c - r + u])?;
        Some(Self {
            sprite_quad: Some(quad),
            ..Self::from_world_aabb(entity, bounds)
        })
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
            sprite_quad: None,
            triangles: None,
        })
    }

    #[must_use]
    pub fn with_triangles(mut self, triangles: impl Into<Arc<[[Vec3; 3]]>>) -> Self {
        self.triangles = Some(triangles.into());
        self
    }

    #[must_use]
    pub const fn entity(&self) -> EntityUuid {
        self.entity
    }

    fn ray_entry(&self, origin: [f64; 3], direction: [f64; 3]) -> Option<(f64, Vec3)> {
        let mut entry = f64::NEG_INFINITY;
        let mut normal = Vec3::ZERO;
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
            if t0.min(t1) > entry {
                entry = t0.min(t1);
                normal = Vec3::ZERO;
                normal[axis] = -speed.signum() as f32;
            }
            exit = exit.min(t0.max(t1));
            if entry > exit {
                return None;
            }
        }
        (exit >= 0.).then_some((entry.max(0.), normal))
    }

    fn intersects_marquee(&self, camera: ViewportCamera3D, marquee: [[f64; 2]; 2]) -> bool {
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
    /// Unit face normal, transformed by the inverse transpose of the instance.
    pub normal: Vec3,
}

/// Picks the nearest candidate intersecting the forward ray, breaking exact ties by entity UUID.
#[must_use]
pub fn pick_ray_3d<'a>(
    ray: Ray3d,
    candidates: impl IntoIterator<Item = &'a PickCandidate3D>,
) -> Option<PickHit3D> {
    pick_wide(
        ray.origin().as_dvec3().to_array(),
        ray.direction().as_dvec3().normalize().to_array(),
        None,
        candidates,
    )
}

pub(super) fn pick_wide<'a>(
    origin: [f64; 3],
    direction: [f64; 3],
    limit: Option<f64>,
    candidates: impl IntoIterator<Item = &'a PickCandidate3D>,
) -> Option<PickHit3D> {
    let [origin, direction] = [origin, direction].map(|xyz| {
        let mut v = Vec3::ZERO.as_dvec3();
        [v.x, v.y, v.z] = xyz;
        v
    });
    let (distance, entity, normal, _) = candidates
        .into_iter()
        .filter_map(|candidate| {
            if let Some(quad) = &candidate.sprite_quad {
                let ray = Ray3d::new(origin.as_vec3(), direction.as_vec3())?;
                let hit =
                    quad.intersect_ray(ray, limit.map_or(f32::MAX, |d| (d as f32).min(f32::MAX)))?;
                return Some((
                    f64::from(hit.distance),
                    candidate.entity,
                    hit.normal,
                    hit.sort_key,
                ));
            }
            let world = candidate.world_from_local.as_daffine3();
            let local = world.matrix3.inverse();
            let local_origin = local * (origin - world.translation);
            // Retain the world ray's parameter through nonuniform scale.
            let local_direction = local * direction;
            let broad = candidate.ray_entry(local_origin.to_array(), local_direction.to_array())?;
            let (distance, normal) = match &candidate.triangles {
                None => (broad.0, broad.1.as_dvec3()),
                Some(triangles) => triangles
                    .iter()
                    .filter_map(|triangle| {
                        // Two-sided Möller–Trumbore. Winding, not the viewing side,
                        // determines the support normal.
                        let [a, b, c] = triangle.map(|point| point.as_dvec3());
                        let (ab, ac) = (b - a, c - a);
                        let p = local_direction.cross(ac);
                        let det = ab.dot(p);
                        if det.abs() <= f64::EPSILON * ab.length() * p.length() {
                            return None;
                        }
                        let offset = local_origin - a;
                        let u = offset.dot(p) / det;
                        if !(0.0..=1.0).contains(&u) {
                            return None;
                        }
                        let q = offset.cross(ab);
                        let v = local_direction.dot(q) / det;
                        let t = ac.dot(q) / det;
                        (v >= 0. && u + v <= 1. && t >= 0.).then(|| (t.abs(), ab.cross(ac)))
                    })
                    .min_by(|a, b| a.0.total_cmp(&b.0))?,
            };
            let normal = (local.transpose() * normal).try_normalize()?.as_vec3();
            Some((distance, candidate.entity, normal, 0.0_f32))
        })
        .min_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| b.3.total_cmp(&a.3))
                .then_with(|| a.1.cmp(&b.1))
        })?;
    if limit.is_some_and(|max| distance > max) {
        return None;
    }
    let position = (origin + direction * distance).as_vec3();
    let distance = distance as f32;
    (position.is_finite() && distance.is_finite()).then_some(PickHit3D {
        entity,
        distance,
        position,
        normal,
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
    pick_box(
        camera.panel_size(),
        min,
        max,
        candidates,
        |candidate, rect| candidate.intersects_marquee(camera, rect),
        |candidate| candidate.entity,
    )
}
