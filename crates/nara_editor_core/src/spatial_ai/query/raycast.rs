//! Ray intersections in scene order. A later collider wins an equal-distance tie.
use super::{
    EntityUuid, LocalCollider3d, LocalColliderShape3d, LocalCylinder3d, LocalRaycastHit3d, Ray3d,
    Vec3, project_axes,
};

fn side_intersections(qa: f32, qb: f32, qc: f32, limit: f32) -> impl Iterator<Item = f32> {
    let disc = qb * qb - 4.0 * qa * qc;
    (qa > 1.0e-10 && disc >= 0.0)
        .then(|| {
            let root = disc.sqrt();
            [(-qb - root) / (2.0 * qa), (-qb + root) / (2.0 * qa)]
        })
        .into_iter()
        .flatten()
        .filter(move |t| (0.0..=limit).contains(t))
}

pub(super) fn raycast_colliders(
    colliders: &[LocalCollider3d],
    ray: Ray3d,
    max_distance: f32,
    ignore: Option<EntityUuid>,
) -> Option<LocalRaycastHit3d> {
    let mut best: Option<LocalRaycastHit3d> = None;
    for collider in colliders {
        if Some(collider.entity) == ignore {
            continue;
        }
        let limit = best.map_or(max_distance, |hit| hit.distance);
        if let Some((distance, point, normal)) = ray_vs_shape(ray, limit, &collider.shape) {
            best = Some(LocalRaycastHit3d {
                entity: collider.entity,
                distance,
                point,
                normal,
            });
        }
    }
    best
}

fn ray_vs_shape(
    ray: Ray3d,
    max_distance: f32,
    shape: &LocalColliderShape3d,
) -> Option<(f32, Vec3, Vec3)> {
    match *shape {
        LocalColliderShape3d::Obb {
            center,
            axes,
            half_extents,
        } => {
            let lo = project_axes(ray.origin() - center, axes);
            let ld = project_axes(ray.direction(), axes);
            let mut t_near = 0.0_f32;
            let mut t_far = max_distance;
            let mut hit_normal = -ray.direction();
            for axis in 0..3 {
                let h = half_extents[axis];
                if ld[axis].abs() <= 1.0e-8 {
                    if !(-h..=h).contains(&lo[axis]) {
                        return None;
                    }
                } else {
                    let inv = 1.0 / ld[axis];
                    let mut t1 = (-h - lo[axis]) * inv;
                    let mut t2 = (h - lo[axis]) * inv;
                    let mut normal = -axes[axis];
                    if t1 > t2 {
                        std::mem::swap(&mut t1, &mut t2);
                        normal = axes[axis];
                    }
                    if t1 > t_near {
                        t_near = t1;
                        hit_normal = normal;
                    }
                    t_far = t_far.min(t2);
                    if t_near > t_far {
                        return None;
                    }
                }
            }
            if t_near > max_distance {
                return None;
            }
            Some((t_near, ray.point_at(t_near), hit_normal))
        }
        LocalColliderShape3d::Sphere { center, radius } => {
            let oc = ray.origin() - center;
            let b = oc.dot(ray.direction());
            let c = oc.dot(oc) - radius * radius;
            let disc = b * b - c;
            if disc < 0.0 {
                return None;
            }
            let sqrt_d = disc.sqrt();
            let t = if -b - sqrt_d >= 0.0 {
                -b - sqrt_d
            } else if -b + sqrt_d >= 0.0 {
                0.0
            } else {
                return None;
            };
            if t > max_distance {
                return None;
            }
            let pt = ray.point_at(t);
            let normal = (pt - center).try_normalize().unwrap_or(-ray.direction());
            Some((t, pt, normal))
        }
        LocalColliderShape3d::Capsule { a, b, radius } => {
            let ab = b - a;
            let len_sq = ab.length_squared();
            if len_sq <= 1.0e-10 {
                return ray_vs_shape(
                    ray,
                    max_distance,
                    &LocalColliderShape3d::Sphere { center: a, radius },
                );
            }
            let closest = a + ab * ((ray.origin() - a).dot(ab) / len_sq).clamp(0.0, 1.0);
            if (ray.origin() - closest).length_squared() <= radius * radius {
                return Some((0.0, ray.origin(), -ray.direction()));
            }
            let axis = ab / len_sq.sqrt();
            let height = len_sq.sqrt();
            let mut best: Option<(f32, Vec3, Vec3)> = None;

            // Infinite cylinder body clamped to [0, height].
            let d_perp = ray.direction() - axis * ray.direction().dot(axis);
            let oa = ray.origin() - a;
            let oa_perp = oa - axis * oa.dot(axis);
            let qa = d_perp.dot(d_perp);
            let qb = 2.0 * oa_perp.dot(d_perp);
            let qc = oa_perp.dot(oa_perp) - radius * radius;
            for t in side_intersections(qa, qb, qc, max_distance) {
                let pt = ray.point_at(t);
                let proj = (pt - a).dot(axis);
                if (0.0..=height).contains(&proj) {
                    let normal = (pt - (a + axis * proj))
                        .try_normalize()
                        .unwrap_or(-ray.direction());
                    best = Some((t, pt, normal));
                    break;
                }
            }
            // End hemispheres.
            for end in [a, b] {
                let limit = best.map_or(max_distance, |hit| hit.0);
                if let Some(hit) = ray_vs_shape(
                    ray,
                    limit,
                    &LocalColliderShape3d::Sphere {
                        center: end,
                        radius,
                    },
                ) {
                    best = Some(hit);
                }
            }
            best
        }
        LocalColliderShape3d::Cylinder(LocalCylinder3d {
            center,
            axes,
            half_height,
            radius,
        }) => {
            let lo = project_axes(ray.origin() - center, axes);
            let ld = project_axes(ray.direction(), axes);
            let mut best: Option<(f32, Vec3, Vec3)> = None;
            // Side wall.
            let qa = ld.x * ld.x + ld.z * ld.z;
            let qb = 2.0 * (lo.x * ld.x + lo.z * ld.z);
            let qc = lo.x * lo.x + lo.z * lo.z - radius * radius;
            if qc <= 0.0 && lo.y.abs() <= half_height {
                return Some((0.0, ray.origin(), -ray.direction()));
            }
            for t in side_intersections(qa, qb, qc, max_distance) {
                let y = lo.y + ld.y * t;
                if y.abs() <= half_height {
                    let lx = lo.x + ld.x * t;
                    let lz = lo.z + ld.z * t;
                    let normal = (axes[0] * lx + axes[2] * lz)
                        .try_normalize()
                        .unwrap_or(-ray.direction());
                    best = Some((t, ray.point_at(t), normal));
                    break;
                }
            }
            // Top & bottom caps.
            if ld.y.abs() > 1.0e-8 {
                for sign in [-1.0_f32, 1.0] {
                    let cap_y = sign * half_height;
                    let t = (cap_y - lo.y) / ld.y;
                    let limit = best.map_or(max_distance, |hit| hit.0);
                    if (0.0..=limit).contains(&t) {
                        let lx = lo.x + ld.x * t;
                        let lz = lo.z + ld.z * t;
                        if lx * lx + lz * lz <= radius * radius {
                            best = Some((t, ray.point_at(t), axes[1] * sign));
                        }
                    }
                }
            }
            best
        }
    }
}
