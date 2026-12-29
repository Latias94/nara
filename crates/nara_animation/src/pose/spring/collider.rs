use super::{GlobalTransform, SpringCollider3d};
use crate::pose::space::EPS;
use afterpose::{
    BoneId,
    spring_bone::{ColliderShape, ExternalSpringCollider, ResolvedCollider, SpringColliderConfig},
};
use nara_core::{Affine3A, Vec3};

#[derive(Clone, Copy)]
pub(super) struct ColliderWorld {
    origin: [f64; 3],
    shape: SpringCollider3d,
    affine_no_trans: Affine3A,
    pub(super) bounds: Bounds,
}

impl ColliderWorld {
    pub(super) fn from_world(
        origin: [f64; 3],
        shape: SpringCollider3d,
        global: &GlobalTransform,
    ) -> Option<Self> {
        let affine = global.affine();
        if !affine.is_finite() {
            return None;
        }
        let affine_no_trans = Affine3A {
            matrix3: affine.matrix3,
            translation: Vec3::ZERO.into(),
        };
        let local = shape.to_afterpose_shape();
        if !is_valid_collider_shape(&local)
            || matches!(local, ColliderShape::Sphere { radius, .. } | ColliderShape::Capsule { radius, .. } if radius <= 0.0)
        {
            return None;
        }
        // Resolve in a floating frame around the collider. The solver receives the
        // original shape and linear map, so its radius uses the identical bound.
        let resolved = SpringColliderConfig {
            bone: BoneId(0),
            shape: local,
        }
        .resolve(affine_no_trans);
        if !is_valid_collider_shape(&resolved.shape) {
            return None;
        }
        let bounds = match resolved.shape {
            ColliderShape::Sphere {
                offset,
                radius,
                inside: false,
            } => Bounds::volume(origin, offset, offset, radius),
            ColliderShape::Capsule {
                head,
                tail,
                radius,
                inside: false,
            } => Bounds::volume(origin, head, tail, radius),
            _ => Bounds::INFINITE,
        };
        Some(Self {
            origin,
            shape,
            affine_no_trans,
            bounds,
        })
    }

    pub(super) fn to_external(self, anchor: [f64; 3]) -> ExternalSpringCollider {
        let relative =
            Vec3::from_array(std::array::from_fn(|i| (self.origin[i] - anchor[i]) as f32));
        ExternalSpringCollider {
            shape: self.shape.to_afterpose_shape(),
            world_transform: Affine3A {
                translation: relative.into(),
                ..self.affine_no_trans
            },
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Bounds {
    min: [f64; 3],
    max: [f64; 3],
}

impl Bounds {
    fn volume(origin: [f64; 3], a: Vec3, b: Vec3, radius: f32) -> Self {
        let pad = f64::from(radius) + 1e-5 * f64::from(a.abs().max(b.abs()).max_element());
        Self {
            min: std::array::from_fn(|i| origin[i] + f64::from(a[i].min(b[i])) - pad),
            max: std::array::from_fn(|i| origin[i] + f64::from(a[i].max(b[i])) + pad),
        }
    }
    const INFINITE: Self = Self {
        min: [f64::NEG_INFINITY; 3],
        max: [f64::INFINITY; 3],
    };

    pub(super) fn intersects(self, other: Self) -> bool {
        (0..3).all(|i| self.min[i] <= other.max[i] && other.min[i] <= self.max[i])
    }

    pub(super) fn chain(origin: [f64; 3], max_reach: f64, radius: f32) -> Self {
        let pad = max_reach + f64::from(radius.max(0.0)) + 1e-4;
        Self {
            min: std::array::from_fn(|i| origin[i] - pad),
            max: std::array::from_fn(|i| origin[i] + pad),
        }
    }
}
fn has_nonzero_direction(v: Vec3) -> bool {
    if !v.is_finite() {
        return false;
    }
    let len_sq = v.length_squared();
    len_sq.is_infinite() || len_sq > EPS * EPS
}

fn is_valid_collider_shape(shape: &ColliderShape) -> bool {
    let radius_ok = |r: f32| r.is_finite() && r >= 0.0;
    match *shape {
        ColliderShape::Sphere { offset, radius, .. } => offset.is_finite() && radius_ok(radius),
        ColliderShape::Capsule {
            head, tail, radius, ..
        } => head.is_finite() && tail.is_finite() && radius_ok(radius),
        ColliderShape::TaperedCapsule {
            head,
            tail,
            radius0,
            radius1,
        } => head.is_finite() && tail.is_finite() && radius_ok(radius0) && radius_ok(radius1),
        ColliderShape::Obb {
            offset,
            rotation,
            half_extents,
        } => {
            let norm = rotation.length_squared();
            offset.is_finite()
                && norm.is_finite()
                && norm > EPS * EPS
                && half_extents.is_finite()
                && half_extents.min_element() >= 0.0
        }
        ColliderShape::HalfSpacePlane { offset, normal } => {
            offset.is_finite() && has_nonzero_direction(normal)
        }
    }
}

/// Resolves external colliders into world/simulation space using `afterpose 0.4.0`'s exact
/// [`SpringColliderConfig::resolve`] geometry (minimum-stretch / Gershgorin scale for
/// containment shapes and inverse-transpose normalized normals for oblique planes, cleanly
/// skipping singular or non-finite transforms without producing NaN).
pub(super) fn resolve_external_colliders(
    external: &[ExternalSpringCollider],
    out: &mut Vec<ResolvedCollider>,
) {
    out.clear();
    for c in external {
        if !c.world_transform.is_finite() || !is_valid_collider_shape(&c.shape) {
            continue;
        }
        let resolved = SpringColliderConfig {
            bone: BoneId(0),
            shape: c.shape,
        }
        .resolve(c.world_transform);
        if is_valid_collider_shape(&resolved.shape) {
            out.push(resolved);
        }
    }
}
