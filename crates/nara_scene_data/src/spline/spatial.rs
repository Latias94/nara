use glam::{DVec3, Mat3, Quat, Vec3};
use nara_ecs::Component;

use nara_core::Aabb3d;

use crate::spatial::Transform3d;

use super::{CatmullRomKind, SplineError, curve::Curve, frames::TransportFrames, impl_sampling};

/// A knot with absolute control points for the incoming and outgoing cubic segments.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct BezierKnot3d {
    pub position: Vec3,
    pub handle_in: Vec3,
    pub handle_out: Vec3,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SplineDef3d {
    #[cfg_attr(feature = "schema", schema(discriminant = 0))]
    CatmullRom {
        points: Vec<Vec3>,
        #[cfg_attr(feature = "serde", serde(default))]
        kind: CatmullRomKind,
        #[cfg_attr(feature = "serde", serde(default))]
        closed: bool,
        #[cfg_attr(feature = "serde", serde(default))]
        up_hint: Option<Vec3>,
    },
    #[cfg_attr(feature = "schema", schema(discriminant = 1))]
    Bezier {
        knots: Vec<BezierKnot3d>,
        #[cfg_attr(feature = "serde", serde(default))]
        closed: bool,
        #[cfg_attr(feature = "serde", serde(default))]
        up_hint: Option<Vec3>,
    },
}

/// A right-handed rotation-minimizing frame. The rotation maps local +X, +Y, and +Z
/// to `tangent`, `normal`, and `binormal`, respectively.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplineFrame3d {
    pub position: Vec3,
    pub tangent: Vec3,
    pub normal: Vec3,
    pub binormal: Vec3,
    pub rotation: Quat,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClosestSplinePoint3d {
    pub position: Vec3,
    pub t: f32,
    /// Arc length along the spline from its start.
    pub distance: f32,
    /// Squared Euclidean distance from the query to `position`.
    pub distance_squared: f32,
}

/// A validated piecewise cubic curve and its parallel-transport frames.
#[derive(Debug, Clone, Component)]
#[require(Transform3d)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize),
    serde(try_from = "SplineDef3d")
)]
pub struct Spline3d {
    definition: SplineDef3d,
    curve: Curve,
    frames: TransportFrames,
}

impl Default for Spline3d {
    fn default() -> Self {
        Self::try_catmull_rom([Vec3::ZERO, Vec3::X], CatmullRomKind::default(), false)
            .expect("the default spline is a unit line")
    }
}

impl PartialEq for Spline3d {
    fn eq(&self, other: &Self) -> bool {
        self.definition == other.definition
    }
}

impl Spline3d {
    /// Builds a Catmull–Rom spline. Open endpoints use the tangent of their adjacent chord.
    pub fn try_catmull_rom(
        points: impl AsRef<[Vec3]>,
        kind: CatmullRomKind,
        closed: bool,
    ) -> Result<Self, SplineError> {
        Self::try_from(SplineDef3d::CatmullRom {
            points: points.as_ref().to_vec(),
            kind,
            closed,
            up_hint: None,
        })
    }

    /// Joins each knot to the next, adding a final segment back to the first knot when closed.
    pub fn try_bezier(
        knots: impl AsRef<[BezierKnot3d]>,
        closed: bool,
    ) -> Result<Self, SplineError> {
        Self::try_from(SplineDef3d::Bezier {
            knots: knots.as_ref().to_vec(),
            closed,
            up_hint: None,
        })
    }

    #[must_use]
    pub const fn definition(&self) -> &SplineDef3d {
        &self.definition
    }

    /// Seeds the initial normal with the projected up hint and rebuilds the frames. The
    /// default hint is +Y. Parallel and zero hints use a deterministic perpendicular axis.
    pub fn try_with_up_hint(mut self, hint: Vec3) -> Result<Self, SplineError> {
        let wide = validate_up_hint(Some(hint))?;
        match &mut self.definition {
            SplineDef3d::CatmullRom { up_hint, .. } | SplineDef3d::Bezier { up_hint, .. } => {
                *up_hint = Some(hint);
            }
        }
        self.frames = TransportFrames::new(&self.curve, wide);
        Ok(self)
    }

    impl_sampling!(Vec3, DVec3::as_vec3);

    #[must_use]
    pub fn sample_frame(&self, t: f32) -> SplineFrame3d {
        let (point, normal) = self.frames.sample(&self.curve, t);
        let tangent = point.tangent.as_vec3();
        let binormal = point.tangent.cross(normal).as_vec3();
        let normal = normal.as_vec3();
        let rotation = Quat::from_mat3(&Mat3::from_cols(tangent, normal, binormal)).normalize();
        SplineFrame3d {
            position: point.position.as_vec3(),
            tangent,
            normal,
            binormal,
            rotation,
        }
    }

    /// Finds the nearest point by scanning the arc table and refining candidate spans.
    #[must_use]
    pub fn closest_point(&self, query: Vec3) -> ClosestSplinePoint3d {
        let t = self.curve.closest_parameter(query.as_dvec3());
        let position = self.sample_position(t);
        ClosestSplinePoint3d {
            position,
            t,
            distance: self.t_to_distance(t),
            distance_squared: if query.is_finite() {
                position.as_dvec3().distance_squared(query.as_dvec3()) as f32
            } else {
                f32::INFINITY
            },
        }
    }

    /// Returns a conservative box formed by the subdivided control hulls.
    #[must_use]
    pub fn bounds(&self) -> Aabb3d {
        let (min, max) = self.curve.bounds();
        Aabb3d::new(min, max).expect("validated control hull")
    }
}

impl TryFrom<SplineDef3d> for Spline3d {
    type Error = SplineError;

    fn try_from(definition: SplineDef3d) -> Result<Self, Self::Error> {
        let (curve, up_hint) = match &definition {
            SplineDef3d::CatmullRom {
                points,
                kind,
                closed,
                up_hint,
            } => (
                Curve::catmull_rom(
                    points.iter().copied().map(Vec3::as_dvec3).collect(),
                    *kind,
                    *closed,
                )?,
                *up_hint,
            ),
            SplineDef3d::Bezier {
                knots,
                closed,
                up_hint,
            } => (
                Curve::bezier(
                    knots
                        .iter()
                        .map(|knot| {
                            [knot.position, knot.handle_in, knot.handle_out].map(Vec3::as_dvec3)
                        })
                        .collect(),
                    *closed,
                )?,
                *up_hint,
            ),
        };
        let frames = TransportFrames::new(&curve, validate_up_hint(up_hint)?);
        Ok(Self {
            definition,
            curve,
            frames,
        })
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for Spline3d {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.definition.serialize(serializer)
    }
}

fn validate_up_hint(hint: Option<Vec3>) -> Result<Option<DVec3>, SplineError> {
    match hint {
        Some(hint) if !hint.is_finite() => Err(SplineError::NonFiniteUpHint),
        _ => Ok(hint.map(Vec3::as_dvec3)),
    }
}
