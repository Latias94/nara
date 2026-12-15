use std::sync::Arc;

use nara_core::Vec2;
use nara_ecs::Component;
use nara_scene::spatial::Transform2d;
use rapier2d::prelude::SharedShape;

use crate::{Collider2d, PhysicsError2d, native_vector, positive_finite, validate_local_shape};

/// Local geometry for line colliders and convex polygons. The primitive variants of
/// [`Collider2d`] are also accepted by queries that take this type.
#[derive(Component, Clone, Debug, PartialEq)]
#[require(Transform2d)]
#[component(summary_tick)]
pub enum ColliderShape2d {
    Primitive(Collider2d),
    /// A two-sided line segment. Attach to a static or kinematic body.
    Segment {
        a: Vec2,
        b: Vec2,
    },
    /// Consecutive two-sided segments. Repeat the first vertex at the end to close the path.
    /// Attach to a static or kinematic body.
    Polyline {
        vertices: Arc<[Vec2]>,
    },
    /// A solid convex polygon built from the hull of these local points.
    ConvexPolygon {
        points: Arc<[Vec2]>,
    },
}

impl From<Collider2d> for ColliderShape2d {
    fn from(primitive: Collider2d) -> Self {
        Self::Primitive(primitive)
    }
}

impl Collider2d {
    #[must_use]
    pub fn segment(a: Vec2, b: Vec2) -> ColliderShape2d {
        ColliderShape2d::Segment { a, b }
    }

    #[must_use]
    pub fn polyline(vertices: impl Into<Arc<[Vec2]>>) -> ColliderShape2d {
        ColliderShape2d::Polyline {
            vertices: vertices.into(),
        }
    }

    #[must_use]
    pub fn convex_polygon(points: impl Into<Arc<[Vec2]>>) -> ColliderShape2d {
        ColliderShape2d::ConvexPolygon {
            points: points.into(),
        }
    }
}

impl ColliderShape2d {
    pub(super) fn is_line(&self) -> bool {
        matches!(self, Self::Segment { .. } | Self::Polyline { .. })
    }

    pub(super) fn native_shape(&self) -> Result<SharedShape, PhysicsError2d> {
        let valid_edge = |a: Vec2, b: Vec2| positive_finite((b - a).length_squared());
        let shape = match self {
            Self::Primitive(shape) => return shape.native_shape(),
            Self::Segment { a, b } if valid_edge(*a, *b) => {
                SharedShape::segment(native_vector(*a), native_vector(*b))
            }
            Self::Polyline { vertices }
                if vertices.len() >= 2
                    && u32::try_from(vertices.len()).is_ok()
                    && vertices.windows(2).all(|edge| valid_edge(edge[0], edge[1])) =>
            {
                SharedShape::polyline(vertices.iter().copied().map(native_vector).collect(), None)
            }
            Self::ConvexPolygon { points }
                if points.len() >= 3
                    && points.iter().all(|point| point.is_finite())
                    && has_nondegenerate_triangle(points) =>
            {
                let points: Vec<_> = points.iter().copied().map(native_vector).collect();
                SharedShape::convex_hull(&points).ok_or(PhysicsError2d::InvalidCollider)?
            }
            _ => return Err(PhysicsError2d::InvalidCollider),
        };
        validate_local_shape(&shape)?;
        Ok(shape)
    }
}

fn has_nondegenerate_triangle(points: &[Vec2]) -> bool {
    let Some((&first, rest)) = points.split_first() else {
        return false;
    };
    let origin = first.as_dvec2();
    let Some(second) = rest
        .iter()
        .map(|p| p.as_dvec2() - origin)
        .find(|edge| edge.length_squared().is_finite() && edge.length_squared() > 0.0)
    else {
        return false;
    };
    let scale = second.length();
    rest.iter().any(|p| {
        let delta = p.as_dvec2() - origin;
        let area2 = second.perp_dot(delta).abs();
        area2.is_finite() && area2 > scale * 1e-9
    })
}
