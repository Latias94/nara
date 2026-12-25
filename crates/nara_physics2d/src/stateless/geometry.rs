use std::sync::Arc;

use nara_core::{Mat3, Vec2};
#[cfg(feature = "rapier")]
use rapier2d::{
    math::Vector,
    prelude::{Collider, ColliderBuilder, SharedShape},
};

#[cfg(feature = "baryx")]
use crate::PhysicsError2d;
#[cfg(feature = "baryx")]
use crate::backend::baryx::BaryxShape2d;
#[cfg(all(feature = "baryx", not(feature = "rapier")))]
use crate::backend::baryx::{compute_static_aabb_2d, to_bx_tf2};
use crate::{Collider2d, PhysicsPose2d};
#[cfg(feature = "rapier")]
use crate::{scene_vector, validate_shape_pose};

use super::CollisionError;

const ABSOLUTE_CORNER_BUDGET: f64 = 1e-4;
const RELATIVE_CORNER_BUDGET: f64 = 1e-5;

/// World-space 2D axis-aligned bounding box for a static collider.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StaticAabb2d {
    pub mins: Vec2,
    pub maxs: Vec2,
}

/// Opaque, backend-independent 2D collision shape for stateless queries and scenes.
#[derive(Clone, Debug)]
pub struct StaticShape2d {
    source: Collider2d,
    convex: bool,
    convex_points: Option<Arc<[Vec2]>>,
    #[cfg(feature = "rapier")]
    rapier: SharedShape,
    #[cfg(all(feature = "baryx", not(feature = "rapier")))]
    baryx: BaryxShape2d,
    #[cfg(all(feature = "baryx", feature = "rapier"))]
    baryx: std::sync::OnceLock<Result<BaryxShape2d, PhysicsError2d>>,
}

impl StaticShape2d {
    /// Validates and builds a reusable static 2D collision shape from [`Collider2d`].
    pub fn new(shape: &Collider2d) -> Result<Self, CollisionError> {
        let convex = matches!(
            shape,
            Collider2d::Box { .. }
                | Collider2d::Circle { .. }
                | Collider2d::CapsuleX { .. }
                | Collider2d::CapsuleY { .. }
                | Collider2d::ConvexPolygon { .. }
        );
        #[cfg(feature = "rapier")]
        let rapier = shape.native_shape()?;
        #[cfg(feature = "rapier")]
        let convex_points = rapier
            .as_convex_polygon()
            .map(|poly| poly.points().iter().copied().map(scene_vector).collect());
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        let baryx = BaryxShape2d::from_collider(shape)?;
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        let convex_points = match shape {
            Collider2d::ConvexPolygon { points } => Some(Arc::clone(points)),
            _ => None,
        };
        Ok(Self {
            source: shape.clone(),
            convex,
            convex_points,
            #[cfg(feature = "rapier")]
            rapier,
            #[cfg(all(feature = "baryx", not(feature = "rapier")))]
            baryx,
            #[cfg(all(feature = "baryx", feature = "rapier"))]
            baryx: std::sync::OnceLock::new(),
        })
    }

    /// Returns the authored [`Collider2d`] geometry.
    #[must_use]
    pub fn source(&self) -> &Collider2d {
        &self.source
    }

    /// Whether this shape is a solid convex primitive or convex polygon.
    #[must_use]
    pub const fn is_convex(&self) -> bool {
        self.convex
    }

    /// Returns the convex polygon hull vertices in local space when this shape is a convex polygon.
    #[must_use]
    pub fn convex_polygon_points(&self) -> Option<&[Vec2]> {
        self.convex_points.as_deref()
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn rapier_shape(&self) -> &SharedShape {
        &self.rapier
    }

    #[cfg(feature = "baryx")]
    pub(crate) fn baryx_shape(&self) -> Result<&BaryxShape2d, PhysicsError2d> {
        #[cfg(not(feature = "rapier"))]
        {
            Ok(&self.baryx)
        }
        #[cfg(feature = "rapier")]
        {
            self.baryx
                .get_or_init(|| BaryxShape2d::from_collider(&self.source))
                .as_ref()
                .map_err(|&error| error)
        }
    }
}

/// Opaque standalone 2D collider accepted by [`super::StaticCollisionScene`].
#[derive(Clone, Debug)]
pub struct StaticCollider2d {
    shape: StaticShape2d,
    pose: PhysicsPose2d,
    sensor: bool,
    enabled: bool,
    user_data: u128,
}

impl StaticCollider2d {
    /// Borrows the collider's opaque shape.
    #[must_use]
    pub fn shape(&self) -> &StaticShape2d {
        &self.shape
    }

    /// Returns the collider's world pose.
    #[must_use]
    pub const fn position(&self) -> &PhysicsPose2d {
        &self.pose
    }

    /// Whether this collider acts as a sensor.
    #[must_use]
    pub const fn is_sensor(&self) -> bool {
        self.sensor
    }

    /// Marks this collider as a sensor or solid collider.
    #[must_use]
    pub const fn with_sensor(mut self, sensor: bool) -> Self {
        self.sensor = sensor;
        self
    }

    /// Whether this collider participates in queries.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Enables or disables this collider for scene queries.
    #[must_use]
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Returns caller-defined metadata stored on this collider.
    #[must_use]
    pub const fn user_data(&self) -> u128 {
        self.user_data
    }

    /// Stores caller-defined metadata on this collider.
    #[must_use]
    pub const fn with_user_data(mut self, user_data: u128) -> Self {
        self.user_data = user_data;
        self
    }

    /// Whether this collider's shape is convex.
    #[must_use]
    pub const fn is_convex(&self) -> bool {
        self.shape.is_convex()
    }

    /// Returns the convex polygon hull vertices in local space when this collider is a convex polygon.
    #[must_use]
    pub fn convex_polygon_points(&self) -> Option<&[Vec2]> {
        self.shape.convex_polygon_points()
    }

    /// Computes this collider's world-space axis-aligned bounding box.
    #[must_use]
    pub fn compute_aabb(&self) -> StaticAabb2d {
        #[cfg(feature = "rapier")]
        {
            let pose = self.pose.native().unwrap_or(rapier2d::math::Pose::IDENTITY);
            let bounds = self.shape.rapier.compute_aabb(&pose);
            StaticAabb2d {
                mins: scene_vector(bounds.mins),
                maxs: scene_vector(bounds.maxs),
            }
        }
        #[cfg(all(not(feature = "rapier"), feature = "baryx"))]
        {
            compute_static_aabb_2d(&self.shape.baryx, self.pose)
        }
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn to_rapier_collider(&self) -> Result<Collider, CollisionError> {
        let pose = self.pose.native()?;
        validate_shape_pose(&self.shape.rapier, &pose)?;
        Ok(ColliderBuilder::new(self.shape.rapier.clone())
            .position(pose)
            .sensor(self.sensor)
            .enabled(self.enabled)
            .user_data(self.user_data)
            .restitution(0.0)
            .build())
    }
}

/// Builds a standalone collider from Nara geometry and a rigid world pose.
///
/// Shape dimensions are in scene units. Use [`affine_box_collider`] for a box whose dimensions
/// and corners should follow a complete visual affine transform.
pub fn shape_collider(
    shape: &Collider2d,
    pose: PhysicsPose2d,
) -> Result<StaticCollider2d, CollisionError> {
    let static_shape = StaticShape2d::new(shape)?;
    #[cfg(feature = "rapier")]
    {
        let native_pose = pose.native()?;
        validate_shape_pose(&static_shape.rapier, &native_pose)?;
    }
    #[cfg(all(not(feature = "rapier"), feature = "baryx"))]
    {
        let tf = to_bx_tf2(pose)?;
        static_shape.baryx.validate_pose(tf)?;
    }
    Ok(StaticCollider2d {
        shape: static_shape,
        pose,
        sensor: false,
        enabled: true,
        user_data: 0,
    })
}

/// Constructs a standalone collider for a local box under a complete 2D affine map.
///
/// The world pose translates to `transform(center)`. The linear map, including shear and
/// reflection, is baked into a convex polygon. All four corners must retain both local offsets
/// and world coordinates within `1e-4 + 1e-5 * abs(expected_coordinate)`. Expected coordinates
/// are computed independently in `f64` from the original inputs.
///
/// # Errors
///
/// Rejects nonfinite inputs, nonpositive half extents, matrices whose last row is not exactly
/// `[0, 0, 1]`, singular maps, and geometry that `f32` hull construction cannot retain.
/// No application-specific coordinate or size limits are imposed.
pub fn affine_box_collider(
    center: Vec2,
    half_extents: Vec2,
    transform: Mat3,
) -> Result<StaticCollider2d, CollisionError> {
    if !half_extents.is_finite() || half_extents.min_element() <= 0.0 {
        return Err(CollisionError::InvalidGeometry(
            "Box half extents must be finite and strictly positive",
        ));
    }
    if !center.is_finite() || !transform.is_finite() {
        return Err(CollisionError::InvalidGeometry(
            "Box center and transform must contain only finite values",
        ));
    }
    if transform.x_axis.z != 0.0 || transform.y_axis.z != 0.0 || transform.z_axis.z != 1.0 {
        return Err(CollisionError::InvalidGeometry(
            "Box transform must be an exact 2D affine matrix",
        ));
    }
    let determinant = f64::from(transform.x_axis.x) * f64::from(transform.y_axis.y)
        - f64::from(transform.x_axis.y) * f64::from(transform.y_axis.x);
    if determinant == 0.0 {
        return Err(CollisionError::InvalidGeometry(
            "Box transform must have a nonsingular linear map",
        ));
    }

    let corners = [
        Vec2::new(-half_extents.x, -half_extents.y),
        Vec2::new(half_extents.x, -half_extents.y),
        Vec2::new(half_extents.x, half_extents.y),
        Vec2::new(-half_extents.x, half_extents.y),
    ];
    let world_center = transform.transform_point2(center);
    let expected_offsets = corners.map(|corner| {
        let x = f64::from(corner.x);
        let y = f64::from(corner.y);
        [
            f64::from(transform.x_axis.x) * x + f64::from(transform.y_axis.x) * y,
            f64::from(transform.x_axis.y) * x + f64::from(transform.y_axis.y) * y,
        ]
    });
    let expected_world = corners.map(|corner| {
        let x = f64::from(center.x) + f64::from(corner.x);
        let y = f64::from(center.y) + f64::from(corner.y);
        [
            f64::from(transform.x_axis.x) * x
                + f64::from(transform.y_axis.x) * y
                + f64::from(transform.z_axis.x),
            f64::from(transform.x_axis.y) * x
                + f64::from(transform.y_axis.y) * y
                + f64::from(transform.z_axis.y),
        ]
    });
    let mut offsets = corners.map(|corner| transform.transform_vector2(corner));
    if !world_center.is_finite()
        || !nondegenerate_quad(offsets)
        || (0..4).any(|index| {
            let edge = offsets[(index + 1) % 4] - offsets[index];
            edge.try_normalize().is_none()
        })
    {
        return Err(CollisionError::InvalidGeometry(
            "Transformed box corners must be finite and nondegenerate with normalizable edges",
        ));
    }
    if turn(offsets[0], offsets[1], offsets[2]) < 0.0 {
        offsets.reverse();
    }

    #[cfg(feature = "rapier")]
    let (native_offsets, rapier) = {
        let points = offsets.map(|point| Vector::new(point.x, point.y));
        let builder =
            ColliderBuilder::convex_hull(&points).ok_or(CollisionError::InvalidGeometry(
                "Solver cannot construct the transformed four-corner convex hull",
            ))?;
        let polygon = builder
            .shape
            .as_convex_polygon()
            .ok_or(CollisionError::InvalidGeometry(
                "The transformed box requires a convex polygon",
            ))?;
        let native_points: [Vector; 4] = polygon.points().try_into().map_err(|_| {
            CollisionError::InvalidGeometry("The convex hull did not retain all four box corners")
        })?;
        let native_offsets = native_points.map(|point| Vec2::new(point.x, point.y));
        if polygon.normals().iter().any(|normal| !normal.is_finite()) {
            return Err(CollisionError::InvalidGeometry(
                "The convex hull cannot retain valid edge normals",
            ));
        }
        (native_offsets, builder.shape)
    };
    #[cfg(all(not(feature = "rapier"), feature = "baryx"))]
    let (native_offsets, baryx) = {
        let bx_pts = offsets.map(crate::backend::baryx::to_bx_vec2);
        let poly = baryx_2d::ConvexPolygon2d::try_from_points(&bx_pts, 0.0).map_err(|_| {
            CollisionError::InvalidGeometry(
                "Solver cannot construct the transformed four-corner convex hull",
            )
        })?;
        if poly.count as usize != 4 {
            return Err(CollisionError::InvalidGeometry(
                "The convex hull did not retain all four box corners",
            ));
        }
        let native_offsets: [Vec2; 4] =
            std::array::from_fn(|i| crate::backend::baryx::from_bx_vec2(poly.vertices[i]));
        (
            native_offsets,
            BaryxShape2d {
                parts: vec![baryx_2d::Shape2d::Polygon(poly)],
            },
        )
    };

    let actual_world = native_offsets.map(|point| world_center + point);
    if !nondegenerate_quad(native_offsets)
        || !nondegenerate_quad(actual_world)
        || !corners_match(&expected_offsets, &native_offsets)
        || !corners_match(&expected_world, &actual_world)
    {
        return Err(CollisionError::InvalidGeometry(
            "The convex hull cannot retain all four corners within the corner budget",
        ));
    }

    let points_arc: Arc<[Vec2]> = Arc::from(native_offsets);
    let source = Collider2d::ConvexPolygon {
        points: Arc::clone(&points_arc),
    };
    let shape = StaticShape2d {
        source,
        convex: true,
        convex_points: Some(points_arc),
        #[cfg(feature = "rapier")]
        rapier,
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        baryx,
        #[cfg(all(feature = "baryx", feature = "rapier"))]
        baryx: std::sync::OnceLock::new(),
    };
    Ok(StaticCollider2d {
        shape,
        pose: PhysicsPose2d::new(world_center, 0.0),
        sensor: false,
        enabled: true,
        user_data: 0,
    })
}

fn nondegenerate_quad(mut vertices: [Vec2; 4]) -> bool {
    if vertices.iter().any(|vertex| !vertex.is_finite()) {
        return false;
    }
    if turn(vertices[0], vertices[1], vertices[2]) < 0.0 {
        vertices.reverse();
    }
    (0..4).all(|index| {
        turn(
            vertices[index],
            vertices[(index + 1) % 4],
            vertices[(index + 2) % 4],
        ) > 0.0
    })
}

fn turn(first: Vec2, second: Vec2, third: Vec2) -> f64 {
    let ax = f64::from(second.x) - f64::from(first.x);
    let ay = f64::from(second.y) - f64::from(first.y);
    let bx = f64::from(third.x) - f64::from(second.x);
    let by = f64::from(third.y) - f64::from(second.y);
    ax * by - ay * bx
}

fn corners_match(expected: &[[f64; 2]; 4], actual: &[Vec2; 4]) -> bool {
    let mut matched = [false; 4];
    expected.iter().all(|expected| {
        let Some(index) = actual.iter().enumerate().position(|(index, actual)| {
            !matched[index]
                && coordinate_matches(expected[0], actual.x)
                && coordinate_matches(expected[1], actual.y)
        }) else {
            return false;
        };
        matched[index] = true;
        true
    })
}

fn coordinate_matches(expected: f64, actual: f32) -> bool {
    (f64::from(actual) - expected).abs()
        <= ABSOLUTE_CORNER_BUDGET + RELATIVE_CORNER_BUDGET * expected.abs()
}
