use std::sync::Arc;

use nara_core::Vec2;
use nara_ecs::Component;
use nara_scene::{
    components::{ColliderGeometrySource, ColliderShapeSource, ColliderSource},
    spatial::Transform,
};
#[cfg(feature = "rapier")]
use rapier2d::prelude::SharedShape;

use crate::PhysicsError2d;
#[cfg(feature = "rapier")]
use crate::{native_vector, positive_finite, validate_local_shape};

/// One collision shape centered on its entity. Sizes are explicit scene units.
///
/// Visual scale and draw depth do not resize or offset the shape. Parent transforms can move
/// static and kinematic colliders. Their orientation follows the transformed local X axis
/// (or Y if X is collapsed), excluding the collider entity's own visual scale.
#[derive(Component, Clone, Debug, PartialEq)]
#[require(Transform)]
#[component(summary_tick)]
pub enum Collider2d {
    Box {
        half_extents: Vec2,
    },
    Circle {
        radius: f32,
    },
    /// `half_height` measures half the length between the two cap centers.
    CapsuleY {
        half_height: f32,
        radius: f32,
    },
    /// `half_height` measures half the horizontal distance between the two cap centers.
    CapsuleX {
        half_height: f32,
        radius: f32,
    },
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

/// Bakes the entity's absolute local scale into a centered shape at hydration.
/// Boxes scale per axis. Circles use the larger magnitude to enclose both axes.
/// Later visual scale changes leave the runtime shape unchanged until rehydrated.
///
/// Returns [`PhysicsError2d::InvalidCollider`] for collapsed or nonfinite scale, or
/// dimensions that cannot produce a valid collision shape.
pub fn resolve_authored_collider(
    source: &ColliderSource,
    transform: &Transform,
) -> Result<Collider2d, PhysicsError2d> {
    resolve_authored_shape(&(*source).into(), transform)
}

/// Resolve the same scaled geometry for simulation and stateless inspection.
pub fn resolve_authored_shape(
    source: &ColliderShapeSource,
    transform: &Transform,
) -> Result<Collider2d, PhysicsError2d> {
    use ColliderShapeSource as Shape;
    let shape = match source
        .scaled(transform.scale.truncate())
        .map_err(|_| PhysicsError2d::InvalidCollider)?
    {
        Shape::Rect { half_extents } => Collider2d::Box { half_extents },
        Shape::Circle { radius } => Collider2d::circle(radius),
        Shape::Capsule {
            half_height,
            radius,
            horizontal,
        } => {
            if horizontal {
                Collider2d::capsule_x(half_height, radius)
            } else {
                Collider2d::capsule_y(half_height, radius)
            }
        }
        Shape::Segment { a, b } => Collider2d::segment(a, b),
        Shape::Polyline { vertices } => Collider2d::polyline(vertices),
        Shape::ConvexPolygon { vertices } => Collider2d::convex_polygon(vertices),
    };
    shape.validate()?;
    Ok(shape)
}

impl Collider2d {
    /// A centered rectangle with the supplied full width and height.
    #[must_use]
    pub fn rect(size: Vec2) -> Self {
        Self::Box {
            half_extents: size * 0.5,
        }
    }

    #[must_use]
    pub const fn circle(radius: f32) -> Self {
        Self::Circle { radius }
    }

    #[must_use]
    pub const fn capsule_y(half_height: f32, radius: f32) -> Self {
        Self::CapsuleY {
            half_height,
            radius,
        }
    }

    #[must_use]
    pub const fn capsule_x(half_height: f32, radius: f32) -> Self {
        Self::CapsuleX {
            half_height,
            radius,
        }
    }

    #[must_use]
    pub fn segment(a: Vec2, b: Vec2) -> Self {
        Self::Segment { a, b }
    }

    #[must_use]
    pub fn polyline(vertices: impl Into<Arc<[Vec2]>>) -> Self {
        Self::Polyline {
            vertices: vertices.into(),
        }
    }

    #[must_use]
    pub fn convex_polygon(points: impl Into<Arc<[Vec2]>>) -> Self {
        Self::ConvexPolygon {
            points: points.into(),
        }
    }

    pub(crate) const fn is_line(&self) -> bool {
        matches!(self, Self::Segment { .. } | Self::Polyline { .. })
    }

    pub(crate) fn validate(&self) -> Result<(), PhysicsError2d> {
        #[cfg(feature = "rapier")]
        {
            self.native_shape().map(|_| ())
        }
        #[cfg(all(not(feature = "rapier"), feature = "baryx"))]
        {
            crate::backend::baryx::BaryxShape2d::from_collider(self).map(|_| ())
        }
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn native_shape(&self) -> Result<SharedShape, PhysicsError2d> {
        let valid_edge = |a: Vec2, b: Vec2| positive_finite((b - a).length_squared());
        let shape = match self {
            Self::Box { half_extents }
                if half_extents.is_finite() && half_extents.min_element() > 0.0 =>
            {
                SharedShape::cuboid(half_extents.x, half_extents.y)
            }
            Self::Circle { radius } if positive_finite(*radius) => SharedShape::ball(*radius),
            Self::CapsuleY {
                half_height,
                radius,
            } if positive_finite(*half_height) && positive_finite(*radius) => {
                SharedShape::capsule_y(*half_height, *radius)
            }
            Self::CapsuleX {
                half_height,
                radius,
            } if positive_finite(*half_height) && positive_finite(*radius) => {
                SharedShape::capsule_x(*half_height, *radius)
            }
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

#[cfg(feature = "rapier")]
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

#[derive(Component)]
pub(crate) struct GeneratedShape {
    collider: Collider2d,
    source_tick: nara_ecs::bevy_ecs::change_detection::Tick,
}

type AuthoredShapes<'w, 's> = nara_ecs::Query<
    'w,
    's,
    (
        nara_ecs::Entity,
        Option<nara_ecs::Ref<'static, ColliderGeometrySource>>,
        Option<&'static Transform>,
        Option<&'static Collider2d>,
        Option<&'static GeneratedShape>,
    ),
    nara_ecs::Or<(
        nara_ecs::With<ColliderGeometrySource>,
        nara_ecs::With<GeneratedShape>,
    )>,
>;

/// Preserve code-owned colliders and bake visual scale only when geometry is authored.
pub(crate) fn hydrate_shapes(mut commands: nara_ecs::Commands, shapes: AuthoredShapes) {
    use nara_ecs::DetectChanges;
    for (entity, source, pose, current, generated) in &shapes {
        if current.is_some() && current != generated.map(|g| &g.collider) {
            if generated.is_some() {
                commands.entity(entity).try_remove::<GeneratedShape>();
            }
            continue;
        }
        let Some(source) = source else {
            commands
                .entity(entity)
                .try_remove::<(GeneratedShape, Collider2d)>();
            continue;
        };
        if current.is_some() && generated.is_some_and(|g| g.source_tick == source.last_changed()) {
            continue;
        }
        if let Ok(shape) = resolve_authored_shape(&source.shape, &pose.copied().unwrap_or_default())
        {
            commands.entity(entity).try_insert((
                GeneratedShape {
                    collider: shape.clone(),
                    source_tick: source.last_changed(),
                },
                shape,
            ));
        }
    }
}
