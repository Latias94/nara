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
}
