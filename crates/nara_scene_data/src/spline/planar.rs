use std::ops::Deref;

use glam::Vec2;
use nara_ecs::Component;

use crate::spatial::Transform;

use super::{BezierKnot2d, CatmullRomKind, SplineDef2d, SplineError};

/// A validated piecewise cubic curve in the plane.
#[derive(Debug, Clone, Default, PartialEq, Component)]
#[require(Transform)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize),
    serde(try_from = "SplineDef2d")
)]
pub struct Spline2d(nara_core::spline::Spline2d);

impl Spline2d {
    /// Builds a Catmull–Rom spline. Open endpoints use the tangent of their adjacent chord.
    pub fn try_catmull_rom(
        points: impl AsRef<[Vec2]>,
        kind: CatmullRomKind,
        closed: bool,
    ) -> Result<Self, SplineError> {
        nara_core::spline::Spline2d::try_catmull_rom(points, kind, closed).map(Self)
    }

    /// Joins each knot to the next, adding a final segment back to the first knot when closed.
    pub fn try_bezier(
        knots: impl AsRef<[BezierKnot2d]>,
        closed: bool,
    ) -> Result<Self, SplineError> {
        nara_core::spline::Spline2d::try_bezier(knots, closed).map(Self)
    }

    /// Unwraps the underlying pure-math [`nara_core::spline::Spline2d`].
    #[must_use]
    pub fn into_inner(self) -> nara_core::spline::Spline2d {
        self.0
    }
}

impl Deref for Spline2d {
    type Target = nara_core::spline::Spline2d;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<nara_core::spline::Spline2d> for Spline2d {
    fn as_ref(&self) -> &nara_core::spline::Spline2d {
        &self.0
    }
}

impl From<nara_core::spline::Spline2d> for Spline2d {
    fn from(inner: nara_core::spline::Spline2d) -> Self {
        Self(inner)
    }
}

impl From<Spline2d> for nara_core::spline::Spline2d {
    fn from(spline: Spline2d) -> Self {
        spline.0
    }
}

impl TryFrom<SplineDef2d> for Spline2d {
    type Error = SplineError;

    fn try_from(definition: SplineDef2d) -> Result<Self, Self::Error> {
        nara_core::spline::Spline2d::try_from(definition).map(Self)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for Spline2d {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}
