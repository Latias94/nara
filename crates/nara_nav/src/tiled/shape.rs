use glam::{DMat3, DVec2, DVec3, Vec3Swizzles};
use nara_core::{Affine3A, Vec3};

use super::{NavObstacleShape3d, NavTileObstacle};

#[derive(Clone, Copy, Debug)]
pub(crate) struct WorldShape {
    basis: DMat3,
    center: DVec3,
    shape: NavObstacleShape3d,
    padding: f64,
}

impl WorldShape {
    pub(crate) fn new(obstacle: NavTileObstacle) -> Self {
        let affine = obstacle.world_transform;
        Self::from_pose(
            affine,
            Vec3::from(affine.translation).as_dvec3(),
            obstacle.shape,
            obstacle.padding,
        )
    }

    pub(super) fn from_pose(
        affine: Affine3A,
        center: DVec3,
        shape: NavObstacleShape3d,
        padding: f32,
    ) -> Self {
        Self {
            basis: DMat3::from_cols(
                Vec3::from(affine.matrix3.x_axis).as_dvec3(),
                Vec3::from(affine.matrix3.y_axis).as_dvec3(),
                Vec3::from(affine.matrix3.z_axis).as_dvec3(),
            ),
            center,
            shape,
            padding: f64::from(padding),
        }
    }

    pub(crate) fn horizontal_center(self) -> DVec2 {
        self.center.xz()
    }

    /// Conservative world-space radius and half-height for standalone cylinder queries.
    pub(crate) fn cylinder_bounds(self) -> (f64, f64) {
        let projected_scale = |row_x: DVec3, row_z: DVec3| {
            let xx = row_x.length_squared();
            let zz = row_z.length_squared();
            (xx.midpoint(zz) + (0.5 * (xx - zz)).hypot(row_x.dot(row_z))).sqrt()
        };
        let radius = match self.shape {
            NavObstacleShape3d::Box { half_extents } => {
                let half = half_extents.as_dvec3();
                [1.0, -1.0]
                    .into_iter()
                    .flat_map(|y_sign| {
                        [1.0, -1.0]
                            .map(move |z_sign| DVec3::new(half.x, y_sign * half.y, z_sign * half.z))
                    })
                    .map(|corner| (self.basis * corner).xz().length())
                    .fold(0.0, f64::max)
            }
            NavObstacleShape3d::Cylinder {
                radius,
                half_height,
            } => {
                let row_x = self.basis.row(0);
                let row_z = self.basis.row(2);
                let disk = projected_scale(row_x.with_y(0.0), row_z.with_y(0.0));
                f64::from(radius) * disk + f64::from(half_height) * self.basis.y_axis.xz().length()
            }
            NavObstacleShape3d::Sphere { radius } => {
                f64::from(radius) * projected_scale(self.basis.row(0), self.basis.row(2))
            }
        };
        (radius + self.padding, self.support(DVec3::Y).y)
    }

    pub(crate) fn carve(
        self,
        center: DVec3,
        island: hodox::identity::IslandId,
    ) -> crate::runtime::Carve {
        // The projected X axis determines yaw. Support along the rotated axes
        // also encloses tilted rigid bodies and sheared parent transforms.
        let axis = self.basis.x_axis.xz().try_normalize().unwrap_or(DVec2::X);
        let yaw = matches!(self.shape, NavObstacleShape3d::Box { .. })
            .then(|| f64::from(hodox::verim::math::atan2(-axis.y as f32, axis.x as f32)));
        let width = |axis: DVec3| self.support(axis).dot(axis);
        let x = if yaw.is_some() {
            DVec3::new(axis.x, 0., axis.y)
        } else {
            DVec3::X
        };
        let half = DVec3::new(width(x), width(DVec3::Y), width(x.cross(DVec3::Y)));
        crate::runtime::Carve {
            local: false,
            center,
            half,
            yaw,
            island,
        }
    }

    fn support(self, direction: DVec3) -> DVec3 {
        let local = self.basis.transpose() * direction;
        let point = match self.shape {
            NavObstacleShape3d::Box { half_extents } => local.signum() * half_extents.as_dvec3(),
            NavObstacleShape3d::Cylinder {
                radius,
                half_height,
            } => {
                let disk = local.xz().normalize_or_zero() * f64::from(radius);
                DVec3::new(disk.x, local.y.signum() * f64::from(half_height), disk.y)
            }
            NavObstacleShape3d::Sphere { radius } => local.normalize_or_zero() * f64::from(radius),
        };
        self.basis * point + direction.normalize_or_zero() * self.padding
    }

    pub(crate) fn intersects_box(self, lower: DVec3, upper: DVec3) -> bool {
        let center = lower.midpoint(upper);
        let offset = self.center - center;
        let half = upper - center;
        closest_support(offset, true, |direction| {
            offset + self.support(direction) + direction.signum() * half
        }) == DVec3::ZERO
    }

    pub(crate) fn horizontal_clearance(self, point: DVec2) -> (DVec2, f64) {
        let offset = self.center.xz() - point;
        let closest = closest_support(DVec3::new(offset.x, 0.0, offset.y), false, |direction| {
            let support = self.support(direction).xz() + offset;
            DVec3::new(support.x, 0.0, support.y)
        })
        .xz();
        if let Some(toward) = closest.try_normalize() {
            return (-toward, closest.length());
        }
        let directions = [
            DVec2::X,
            DVec2::Y,
            self.basis.x_axis.xz().perp().normalize_or_zero(),
            self.basis.y_axis.xz().perp().normalize_or_zero(),
            self.basis.z_axis.xz().perp().normalize_or_zero(),
            (-offset).normalize_or_zero(),
        ];
        directions
            .into_iter()
            .flat_map(|direction| [direction, -direction])
            .filter(|direction| *direction != DVec2::ZERO)
            .map(|direction| {
                let support = self.support(DVec3::new(direction.x, 0.0, direction.y)).xz();
                (direction, -(support + offset).dot(direction).max(0.0))
            })
            .max_by(|(_, first), (_, second)| first.total_cmp(second))
            .unwrap_or((DVec2::X, 0.0))
    }
}

// Find the closest point to the origin in a convex shape given its support function.
// Intersection tests can stop at a separating plane and conservatively admit contact
// when the simplex cannot make further progress.
fn closest_support(
    offset: DVec3,
    intersection_only: bool,
    support: impl Fn(DVec3) -> DVec3,
) -> DVec3 {
    let mut simplex = [DVec3::ZERO; 4];
    let mut count = 1;
    let mut nearest = support((-offset).try_normalize().unwrap_or(DVec3::X));
    simplex[0] = nearest;
    for _ in 0..32 {
        let Some(direction) = (-nearest).try_normalize() else {
            return DVec3::ZERO;
        };
        let next = support(direction);
        let plane = next.dot(direction);
        let epsilon = 64.0 * f64::EPSILON * next.abs().max(nearest.abs()).max_element().max(1.0);
        if intersection_only && plane < -epsilon {
            return nearest;
        }
        if plane + nearest.length() <= epsilon || simplex[..count].contains(&next) {
            return if intersection_only {
                DVec3::ZERO
            } else {
                nearest
            };
        }
        simplex[count] = next;
        count += 1;
        let (point, mask) = closest_simplex(&simplex[..count]);
        if point.length_squared() <= epsilon * epsilon || mask == 0b1111 {
            return DVec3::ZERO;
        }
        let mut retained = 0;
        for index in 0..count {
            if mask & (1 << index) != 0 {
                simplex[retained] = simplex[index];
                retained += 1;
            }
        }
        (nearest, count) = (point, retained);
    }
    if intersection_only {
        DVec3::ZERO
    } else {
        nearest
    }
}

fn closest_simplex(points: &[DVec3]) -> (DVec3, u8) {
    if let &[first, second, third, fourth] = points {
        let (edge, side, top) = (second - first, third - first, fourth - first);
        let determinant = edge.dot(side.cross(top));
        if determinant != 0.0 {
            let weights = [
                (-first).dot(side.cross(top)),
                edge.dot((-first).cross(top)),
                edge.dot(side.cross(-first)),
            ]
            .map(|value| value / determinant);
            if weights.iter().all(|&weight| weight >= 0.0) && weights.iter().sum::<f64>() <= 1.0 {
                return (DVec3::ZERO, 0b1111);
            }
        }
    }
    let mut nearest = (points[0], 1);
    let mut consider = |point: DVec3, mask| {
        if point.length_squared() < nearest.0.length_squared() {
            nearest = (point, mask);
        }
    };
    for (index, &first) in points.iter().enumerate() {
        let mask = 1 << index;
        consider(first, mask);
        for (second_index, &second) in points.iter().enumerate().skip(index + 1) {
            let edge = second - first;
            let along = -first.dot(edge) / edge.length_squared();
            let mask = mask | 1 << second_index;
            if 0.0 < along && along < 1.0 {
                consider(first + edge * along, mask);
            }
            for (third_index, &third) in points.iter().enumerate().skip(second_index + 1) {
                let side = third - first;
                let normal = edge.cross(side);
                let squared = normal.length_squared();
                let along = (-first).cross(side).dot(normal) / squared;
                let across = edge.cross(-first).dot(normal) / squared;
                if along > 0.0 && across > 0.0 && along + across < 1.0 {
                    consider(
                        first + edge * along + side * across,
                        mask | 1 << third_index,
                    );
                }
            }
        }
    }
    nearest
}

#[cfg(test)]
mod tests {
    use nara_core::{Affine3A, Quat};
    use nara_ecs::World;

    use super::*;
    use crate::NavObstacle3d;

    fn obstacle(shape: NavObstacleShape3d, scale: Vec3, padding: f32) -> WorldShape {
        let obstacle = NavTileObstacle::new(
            World::new().spawn_empty().id(),
            NavObstacle3d {
                shape,
                padding,
                ..Default::default()
            },
            Affine3A::from_scale_rotation_translation(scale, Quat::IDENTITY, Vec3::ZERO),
        )
        .unwrap();
        WorldShape::new(obstacle)
    }

    #[test]
    fn avoidance_uses_the_box_corner_and_the_short_side_of_an_elongated_box() {
        let box_shape = NavObstacleShape3d::Box {
            half_extents: Vec3::ONE,
        };
        let (outward, distance) =
            obstacle(box_shape, Vec3::ONE, 0.0).horizontal_clearance(DVec2::splat(1.1));
        assert!(outward.abs_diff_eq(DVec2::ONE.normalize(), 1e-10));
        assert!((distance - 0.1 * 2.0_f64.sqrt()).abs() < 1e-10);
        let (outward, distance) = obstacle(box_shape, Vec3::new(30.0, 1.0, 0.1), 0.0)
            .horizontal_clearance(DVec2::new(20.0, 0.5));
        assert!(outward.abs_diff_eq(DVec2::Y, 1e-8));
        assert!((distance - 0.4).abs() < 1e-8);
    }

    #[test]
    fn a_flattened_spheres_padding_has_world_units_in_every_direction() {
        let sphere = obstacle(
            NavObstacleShape3d::Sphere { radius: 1.0 },
            Vec3::new(10.0, 0.1, 10.0),
            0.1,
        );
        assert!(!sphere.intersects_box(DVec3::new(8.0, -0.05, 8.0), DVec3::new(8.1, 0.05, 8.1)));
        assert!(sphere.intersects_box(
            DVec3::new(10.04, -0.01, -0.01),
            DVec3::new(10.08, 0.01, 0.01)
        ));
        assert!(
            !sphere.intersects_box(DVec3::new(-0.01, 0.25, -0.01), DVec3::new(0.01, 0.3, 0.01))
        );
    }
}
