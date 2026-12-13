use glam::{DVec3, Vec2};
use nara_ecs::Component;

use crate::spatial::Transform2d;

use super::{CatmullRomKind, SplineError, curve::Curve, impl_sampling};

/// A knot with absolute control points for the incoming and outgoing cubic segments.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BezierKnot2d {
    pub position: Vec2,
    pub handle_in: Vec2,
    pub handle_out: Vec2,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SplineDef2d {
    #[cfg_attr(feature = "schema", schema(discriminant = 0))]
    CatmullRom {
        points: Vec<Vec2>,
        #[cfg_attr(feature = "serde", serde(default))]
        kind: CatmullRomKind,
        #[cfg_attr(feature = "serde", serde(default))]
        closed: bool,
    },
    #[cfg_attr(feature = "schema", schema(discriminant = 1))]
    Bezier {
        knots: Vec<BezierKnot2d>,
        #[cfg_attr(feature = "serde", serde(default))]
        closed: bool,
    },
}

/// An arc-length sample and its left-hand planar frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplineSample2d {
    pub position: Vec2,
    pub tangent: Vec2,
    pub normal: Vec2,
    /// Arc length from the start of the spline.
    pub distance: f32,
    pub t: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClosestSplinePoint2d {
    pub position: Vec2,
    pub t: f32,
    /// Arc length along the spline from its start.
    pub distance: f32,
    /// Squared Euclidean distance from the query to `position`.
    pub distance_squared: f32,
}

/// A validated piecewise cubic curve in the plane.
#[derive(Debug, Clone, Component)]
#[require(Transform2d)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize),
    serde(try_from = "SplineDef2d")
)]
pub struct Spline2d {
    definition: SplineDef2d,
    curve: Curve,
}

impl Default for Spline2d {
    fn default() -> Self {
        Self::try_catmull_rom([Vec2::ZERO, Vec2::X], CatmullRomKind::default(), false)
            .expect("the default spline is a unit line")
    }
}

impl PartialEq for Spline2d {
    fn eq(&self, other: &Self) -> bool {
        self.definition == other.definition
    }
}

impl Spline2d {
    /// Builds a Catmull–Rom spline. Open endpoints use the tangent of their adjacent chord.
    pub fn try_catmull_rom(
        points: impl AsRef<[Vec2]>,
        kind: CatmullRomKind,
        closed: bool,
    ) -> Result<Self, SplineError> {
        Self::try_from(SplineDef2d::CatmullRom {
            points: points.as_ref().to_vec(),
            kind,
            closed,
        })
    }

    /// Joins each knot to the next, adding a final segment back to the first knot when closed.
    pub fn try_bezier(
        knots: impl AsRef<[BezierKnot2d]>,
        closed: bool,
    ) -> Result<Self, SplineError> {
        Self::try_from(SplineDef2d::Bezier {
            knots: knots.as_ref().to_vec(),
            closed,
        })
    }

    #[must_use]
    pub const fn definition(&self) -> &SplineDef2d {
        &self.definition
    }

    impl_sampling!(Vec2, to_vec2);

    #[must_use]
    pub fn sample_normal(&self, t: f32) -> Vec2 {
        self.sample_tangent(t).perp()
    }

    /// Signed geometric curvature in inverse world units, with zero at stationary points.
    #[must_use]
    pub fn sample_signed_curvature(&self, t: f32) -> f32 {
        let (index, local) = self.curve.split_parameter(t);
        let cubic = self.curve.segments[index].cubic;
        let velocity = cubic.velocity(local);
        let speed = velocity.length();
        if speed == 0.0 {
            return 0.0;
        }
        let tangent = velocity / speed;
        let curvature = tangent.cross(cubic.acceleration(local) / speed).z / speed;
        let limit = f64::from(f32::MAX);
        curvature.clamp(-limit, limit) as f32
    }

    #[must_use]
    pub fn sample_at_distance_frame(&self, distance: f32) -> SplineSample2d {
        let (index, local) = self.curve.parameter_at_distance(distance);
        let cubic = self.curve.segments[index].cubic;
        let tangent = to_vec2(cubic.tangent(local));
        SplineSample2d {
            position: to_vec2(cubic.position(local)),
            tangent,
            normal: tangent.perp(),
            distance: self.curve.distance_at_parameter(index, local),
            t: self.curve.combine_parameter(index, local),
        }
    }

    /// Finds the nearest point by scanning the arc table and refining candidate spans.
    #[must_use]
    pub fn closest_point(&self, query: Vec2) -> ClosestSplinePoint2d {
        let t = self.curve.closest_parameter(to_dvec3(query));
        let position = self.sample_position(t);
        ClosestSplinePoint2d {
            position,
            t,
            distance: self.t_to_distance(t),
            distance_squared: if query.is_finite() {
                position.as_dvec2().distance_squared(query.as_dvec2()) as f32
            } else {
                f32::INFINITY
            },
        }
    }

    /// Returns the minimum and maximum of the subdivided control hulls.
    #[must_use]
    pub fn bounds(&self) -> (Vec2, Vec2) {
        let (min, max) = self.curve.bounds();
        (min.truncate(), max.truncate())
    }
}

impl TryFrom<SplineDef2d> for Spline2d {
    type Error = SplineError;

    fn try_from(definition: SplineDef2d) -> Result<Self, Self::Error> {
        let curve = match &definition {
            SplineDef2d::CatmullRom {
                points,
                kind,
                closed,
            } => Curve::catmull_rom(
                points.iter().copied().map(to_dvec3).collect(),
                *kind,
                *closed,
            )?,
            SplineDef2d::Bezier { knots, closed } => Curve::bezier(
                knots
                    .iter()
                    .map(|knot| [knot.position, knot.handle_in, knot.handle_out].map(to_dvec3))
                    .collect(),
                *closed,
            )?,
        };
        Ok(Self { definition, curve })
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for Spline2d {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.definition.serialize(serializer)
    }
}

fn to_dvec3(point: Vec2) -> DVec3 {
    point.as_dvec2().extend(0.0)
}

fn to_vec2(point: DVec3) -> Vec2 {
    point.truncate().as_vec2()
}
