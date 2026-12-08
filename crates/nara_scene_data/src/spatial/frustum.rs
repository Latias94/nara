use bevy_ecs::component::Component;
use nara_core::{Aabb3d, BoundingSphere, Mat4, Vec3, Vec4};

/// Whether a renderer found the entity visible to at least one view in its latest cull pass.
/// This result is distinct from the hierarchy's inherited visibility policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Component)]
pub struct ViewVisibility(bool);

impl ViewVisibility {
    pub const HIDDEN: Self = Self(false);
    pub const VISIBLE: Self = Self(true);

    #[must_use]
    pub const fn get(self) -> bool {
        self.0
    }
}

/// The world-space volume satisfying a WGPU clip transform, with depth in `0..=w`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frustum {
    planes: [Plane; 6],
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Plane {
    normal: [f64; 3],
    offset: f64,
    normal_length: f64,
}

impl Frustum {
    /// Extracts inward-facing planes from a finite world-to-clip matrix.
    /// Supports forward and reverse depth. An infinite far plane accepts all points.
    #[must_use]
    pub fn from_clip_matrix(clip_from_world: Mat4) -> Option<Self> {
        if !clip_from_world.is_finite() {
            return None;
        }
        let [x, y, z, w] = [0, 1, 2, 3].map(|index| clip_from_world.row(index));
        let combine = |left: Vec4, right: Vec4, sign: f64| {
            let left = left.to_array();
            let right = right.to_array();
            std::array::from_fn(|i| f64::from(left[i]) + sign * f64::from(right[i]))
        };
        let coefficients = [
            combine(w, x, 1.0),
            combine(w, x, -1.0),
            combine(w, y, 1.0),
            combine(w, y, -1.0),
            z.to_array().map(f64::from),
            combine(w, z, -1.0),
        ];
        let planes = coefficients.map(|[x, y, z, offset]| Plane {
            normal: [x, y, z],
            offset,
            normal_length: (x * x + y * y + z * z).sqrt(),
        });
        if planes[..4].iter().any(|plane| plane.normal_length == 0.0)
            || planes[4..]
                .iter()
                .filter(|plane| plane.normal_length == 0.0)
                .count()
                > 1
            || planes
                .iter()
                .any(|plane| plane.normal_length == 0.0 && plane.offset < 0.0)
        {
            return None;
        }
        Some(Self { planes })
    }

    /// Returns `false` when the box is entirely outside a plane.
    #[must_use]
    pub fn intersects_aabb(&self, bounds: Aabb3d) -> bool {
        let min = bounds.min().to_array();
        let max = bounds.max().to_array();
        self.planes.iter().all(|plane| {
            let support = std::array::from_fn(|i| {
                if plane.normal[i] < 0.0 {
                    min[i]
                } else {
                    max[i]
                }
            });
            plane.distance_numerator(Vec3::from_array(support)) >= 0.0
        })
    }

    /// Returns `false` when the sphere is entirely outside a plane.
    #[must_use]
    pub fn intersects_sphere(&self, sphere: BoundingSphere) -> bool {
        self.planes.iter().all(|plane| {
            plane.distance_numerator(sphere.center())
                >= -f64::from(sphere.radius()) * plane.normal_length
        })
    }
}

impl Plane {
    fn distance_numerator(self, point: Vec3) -> f64 {
        let [x, y, z] = point.to_array().map(f64::from);
        self.normal[0] * x + self.normal[1] * y + self.normal[2] * z + self.offset
    }
}

#[cfg(test)]
mod tests {
    use nara_core::camera::rh::proj::directx::{perspective, perspective_infinite_reverse};

    use super::*;

    #[test]
    fn depth_planes_handle_forward_and_infinite_reverse_projection() {
        let extent = Vec3::splat(0.05);
        let bounds = |center: Vec3| Aabb3d::new(center - extent, center + extent).unwrap();
        let sphere = |center: Vec3| BoundingSphere::new(center, 0.05).unwrap();
        let forward = perspective(1.0, 1.0, 0.1, 10.0);
        let reverse = perspective_infinite_reverse(1.0, 1.0, 0.1);
        for (matrix, sees_distant) in [(forward, false), (reverse, true)] {
            let frustum = Frustum::from_clip_matrix(matrix).unwrap();
            assert!(frustum.intersects_aabb(bounds(Vec3::NEG_Z)));
            assert!(!frustum.intersects_aabb(bounds(Vec3::Z)));
            assert!(!frustum.intersects_sphere(sphere(Vec3::new(2.0, 0.0, -1.0))));
            assert_eq!(
                frustum.intersects_sphere(sphere(Vec3::NEG_Z * 30.0)),
                sees_distant
            );
        }
        assert!(Frustum::from_clip_matrix(Mat4::ZERO).is_none());
    }
}
