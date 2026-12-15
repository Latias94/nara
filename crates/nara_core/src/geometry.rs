use std::borrow::Borrow;

use glam::{Affine3A, DVec3, Vec3};

/// A 3D ray with a finite origin and a unit direction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ray3d {
    origin: Vec3,
    direction: Vec3,
}

impl Ray3d {
    /// Normalizes the direction. Returns `None` for nonfinite inputs or a zero direction.
    #[must_use]
    pub fn new(origin: Vec3, direction: Vec3) -> Option<Self> {
        if !origin.is_finite() || !direction.is_finite() {
            return None;
        }

        // Widen before squaring so even the smallest and largest finite f32 directions work.
        let wide = direction.as_dvec3();
        let length_squared = wide.length_squared();
        if length_squared == 0.0 {
            return None;
        }
        // A rounded unit direction retains its components when used to reconstruct the ray.
        let direction = if (length_squared - 1.0).abs() <= f64::from(f32::EPSILON) {
            direction
        } else {
            (wide / length_squared.sqrt()).as_vec3()
        };
        Some(Self { origin, direction })
    }

    #[must_use]
    pub const fn origin(self) -> Vec3 {
        self.origin
    }

    #[must_use]
    pub const fn direction(self) -> Vec3 {
        self.direction
    }

    /// Returns the point at the given signed distance from the origin.
    #[must_use]
    pub fn point_at(self, distance: f32) -> Vec3 {
        self.origin + self.direction * distance
    }
}

/// A closed, axis-aligned 3D box with finite, ordered bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aabb3d {
    min: Vec3,
    max: Vec3,
}

impl Aabb3d {
    /// Returns `None` if a bound is nonfinite or a minimum component exceeds its maximum.
    #[must_use]
    pub fn new(min: Vec3, max: Vec3) -> Option<Self> {
        if min.is_finite() && max.is_finite() && min.cmple(max).all() {
            Some(Self { min, max })
        } else {
            None
        }
    }

    /// Returns `None` for negative half extents or bounds outside finite coordinates.
    #[must_use]
    pub fn from_center_half_extents(center: Vec3, half_extents: Vec3) -> Option<Self> {
        if !half_extents.cmpge(Vec3::ZERO).all() {
            return None;
        }
        let center = center.as_dvec3();
        let half_extents = half_extents.as_dvec3();
        let min = center - half_extents;
        let max = center + half_extents;
        let limit = DVec3::splat(f64::from(f32::MAX));
        if min.cmplt(-limit).any() || max.cmpgt(limit).any() {
            return None;
        }
        Self::new(min.as_vec3(), max.as_vec3())
    }

    /// Encloses all points, returning `None` for an empty input or a nonfinite point.
    #[must_use]
    pub fn from_points(points: impl IntoIterator<Item = impl Borrow<Vec3>>) -> Option<Self> {
        let mut points = points.into_iter();
        let first = *points.next()?.borrow();
        let initial = Self::new(first, first)?;
        points.try_fold(initial, |bounds, point| {
            let point = *point.borrow();
            point.is_finite().then(|| Self {
                min: bounds.min.min(point),
                max: bounds.max.max(point),
            })
        })
    }

    #[must_use]
    pub const fn min(self) -> Vec3 {
        self.min
    }

    #[must_use]
    pub const fn max(self) -> Vec3 {
        self.max
    }

    #[must_use]
    pub fn center(self) -> Vec3 {
        self.min.as_dvec3().midpoint(self.max.as_dvec3()).as_vec3()
    }

    #[must_use]
    pub fn half_extents(self) -> Vec3 {
        ((self.max.as_dvec3() - self.min.as_dvec3()) * 0.5).as_vec3()
    }

    #[must_use]
    pub fn size(self) -> Vec3 {
        self.max - self.min
    }

    #[must_use]
    pub fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    /// Tests for overlap, including touching faces, edges, or vertices.
    #[must_use]
    pub fn intersects(self, other: Self) -> bool {
        self.min.cmple(other.max).all() && other.min.cmple(self.max).all()
    }

    /// Returns the first nonnegative hit distance, or zero for a ray starting inside.
    /// A hit outside the finite `f32` distance range returns `None`.
    #[must_use]
    pub fn intersect_ray(self, ray: Ray3d) -> Option<f32> {
        let origin = ray.origin().as_dvec3();
        let direction = ray.direction().as_dvec3();
        let lower = self.min.as_dvec3() - origin;
        let upper = self.max.as_dvec3() - origin;
        let mut near = 0.0_f64;
        let mut far = f64::INFINITY;
        for axis in 0..3 {
            let (lower, upper, speed) = (lower[axis], upper[axis], direction[axis]);
            if speed == 0.0 {
                if lower > 0.0 || upper < 0.0 {
                    return None;
                }
            } else {
                let start = lower / speed;
                let end = upper / speed;
                near = near.max(start.min(end));
                far = far.min(start.max(end));
                if near > far {
                    return None;
                }
            }
        }
        if near > f64::from(f32::MAX) {
            return None;
        }
        Some(near as f32)
    }

    /// Tests whether a point is on or inside all six bounds.
    #[must_use]
    pub fn contains(self, point: Vec3) -> bool {
        self.min.cmple(point).all() && point.cmple(self.max).all()
    }

    /// Encloses the transformed box, including under reflection, shear, and nonuniform scale.
    /// Returns `None` if the transform is nonfinite or the enclosure exceeds finite `f32` bounds.
    #[must_use]
    pub fn transformed(self, transform: Affine3A) -> Option<Self> {
        if !transform.is_finite() {
            return None;
        }

        let min = self.min.as_dvec3();
        let max = self.max.as_dvec3();
        let transposed = transform.matrix3.transpose();
        let rows = [transposed.x_axis, transposed.y_axis, transposed.z_axis];
        let translation = transform.translation.to_array();
        let bounds = std::array::from_fn(|axis| {
            let row = rows[axis].as_dvec3();
            let a = row * min;
            let b = row * max;
            let offset = translation[axis];
            (
                -affine_upper_bound(-a.min(b), -offset),
                affine_upper_bound(a.max(b), offset),
            )
        });
        Self::new(
            Vec3::from_array(bounds.map(|(lower, _)| lower)),
            Vec3::from_array(bounds.map(|(_, upper)| upper)),
        )
    }
}

fn affine_upper_bound(products: DVec3, offset: f32) -> f32 {
    // The f32 products are exact in f64. TwoSum recovers each addition's rounding error.
    let mut sum = products.x;
    for term in [products.y, products.z, f64::from(offset)] {
        let rounded = sum + term;
        let rounded_term = rounded - sum;
        let error = (sum - (rounded - rounded_term)) + (term - rounded_term);
        sum = if error > 0.0 {
            rounded.next_up()
        } else {
            rounded
        };
    }
    let rounded = sum as f32;
    let bound = if f64::from(rounded) < sum {
        rounded.next_up()
    } else {
        rounded
    };

    // Include the extremum as evaluated by glam's f32 affine arithmetic as well.
    let [x, y, z] = products.as_vec3().to_array();
    let native = x + y + z + offset;
    if native.is_finite() {
        bound.max(native)
    } else {
        bound
    }
}

/// A closed 3D sphere with a finite center and a finite, nonnegative radius.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoundingSphere {
    center: Vec3,
    radius: f32,
}

impl BoundingSphere {
    /// Returns `None` for nonfinite inputs or a negative radius.
    #[must_use]
    pub fn new(center: Vec3, radius: f32) -> Option<Self> {
        if center.is_finite() && radius.is_finite() && radius >= 0.0 {
            Some(Self { center, radius })
        } else {
            None
        }
    }

    #[must_use]
    pub const fn center(self) -> Vec3 {
        self.center
    }

    #[must_use]
    pub const fn radius(self) -> f32 {
        self.radius
    }

    /// Tests whether the point is inside or on the sphere.
    #[must_use]
    pub fn contains(self, point: Vec3) -> bool {
        let distance_squared = self.center.as_dvec3().distance_squared(point.as_dvec3());
        distance_squared <= f64::from(self.radius).powi(2)
    }

    /// Tests for overlap, including tangency.
    #[must_use]
    pub fn intersects(self, other: Self) -> bool {
        let radii = f64::from(self.radius) + f64::from(other.radius);
        self.center
            .as_dvec3()
            .distance_squared(other.center.as_dvec3())
            <= radii.powi(2)
    }

    /// Encloses the box, returning `None` if the radius cannot fit in a finite `f32`.
    #[must_use]
    pub fn from_aabb(bounds: Aabb3d) -> Option<Self> {
        let center = bounds.center();
        let wide = center.as_dvec3();
        let distance_squared = (wide - bounds.min().as_dvec3())
            .max(bounds.max().as_dvec3() - wide)
            .length_squared();
        let radius = distance_squared.sqrt() as f32;
        let radius = if f64::from(radius).powi(2) < distance_squared {
            radius.next_up()
        } else {
            radius
        };
        Self::new(center, radius)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_construction_and_union_preserve_finite_closed_bounds() {
        let bounds = Aabb3d::from_center_half_extents(Vec3::ONE, Vec3::ONE).unwrap();
        assert_eq!(bounds.min(), Vec3::ZERO);
        assert_eq!(bounds.size(), Vec3::splat(2.0));
        let points = [Vec3::splat(3.0), Vec3::splat(2.0)];
        let other = Aabb3d::from_points(points.as_slice()).unwrap();
        assert!(bounds.intersects(other));
        assert_eq!(bounds.union(other).max(), Vec3::splat(3.0));
        assert!(Aabb3d::from_center_half_extents(Vec3::splat(f32::MAX), -Vec3::ONE).is_none());
        assert!(Aabb3d::from_points([Vec3::ONE, Vec3::NAN]).is_none());
        assert!(Aabb3d::from_points(Vec::<Vec3>::new()).is_none());
    }

    #[test]
    fn box_rejects_bounds_that_round_back_to_finite_limits() {
        let center = Vec3::new(f32::MAX, 0.0, 0.0);
        let half = Vec3::new(2.0_f32.powi(102), 0.0, 0.0);
        assert!(Aabb3d::from_center_half_extents(center, half).is_none());
        assert!(Aabb3d::from_center_half_extents(-center, half).is_none());
    }

    #[test]
    fn ray_rejects_hits_just_beyond_the_finite_distance_limit() {
        let point = Vec3::new(f32::MAX, 0.0, 0.0);
        let bounds = Aabb3d::new(point, point).unwrap();
        let origin = Vec3::new(-2.0_f32.powi(102), 0.0, 0.0);
        assert_eq!(
            bounds.intersect_ray(Ray3d::new(origin, Vec3::X).unwrap()),
            None
        );
        assert_eq!(
            bounds.intersect_ray(Ray3d::new(Vec3::ZERO, Vec3::X).unwrap()),
            Some(f32::MAX)
        );
    }

    #[test]
    fn ray_intersection_handles_parallel_axes_and_inside_origins() {
        let bounds = Aabb3d::new(-Vec3::ONE, Vec3::ONE).unwrap();
        let hit = Ray3d::new(Vec3::new(3.0, 1.0, 0.0), Vec3::NEG_X).unwrap();
        let inside = Ray3d::new(Vec3::ZERO, Vec3::Y).unwrap();
        let parallel_miss = Ray3d::new(Vec3::new(3.0, 2.0, 0.0), Vec3::NEG_X).unwrap();
        let behind = Ray3d::new(Vec3::new(3.0, 0.0, 0.0), Vec3::X).unwrap();
        assert_eq!(bounds.intersect_ray(hit), Some(2.0));
        assert_eq!(bounds.intersect_ray(inside), Some(0.0));
        assert_eq!(bounds.intersect_ray(parallel_miss), None);
        assert_eq!(bounds.intersect_ray(behind), None);
    }

    #[test]
    fn enclosing_sphere_covers_corners_even_when_the_square_root_rounds_down() {
        let half = Vec3::new(1.0, 2.0_f32.powi(-26), 0.0);
        let bounds = Aabb3d::from_center_half_extents(Vec3::ZERO, half).unwrap();
        let sphere = BoundingSphere::from_aabb(bounds).unwrap();
        assert!(sphere.contains(bounds.max()));
    }

    #[test]
    fn enclosing_sphere_covers_corners_and_tests_tangency() {
        let bounds = Aabb3d::new(-Vec3::ONE, Vec3::ONE).unwrap();
        let sphere = BoundingSphere::from_aabb(bounds).unwrap();
        assert!(sphere.contains(bounds.min()));
        assert!(sphere.contains(bounds.max()));
        assert!(sphere.contains(Vec3::new(1.0, -1.0, 1.0)));
        assert!(!sphere.contains(Vec3::splat(2.0)));
        let unit = BoundingSphere::new(Vec3::ZERO, 1.0).unwrap();
        assert!(unit.intersects(BoundingSphere::new(Vec3::new(2.0, 0.0, 0.0), 1.0).unwrap()));
        assert!(!unit.intersects(BoundingSphere::new(Vec3::new(2.01, 0.0, 0.0), 1.0).unwrap()));
    }
}
