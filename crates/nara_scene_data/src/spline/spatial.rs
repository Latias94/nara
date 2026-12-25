use std::ops::Deref;

use glam::Vec3;
use nara_ecs::Component;

use crate::spatial::Transform;

use super::{BezierKnot3d, CatmullRomKind, SplineDef3d, SplineError};

/// A validated piecewise cubic curve and its parallel-transport frames.
#[derive(Debug, Clone, Default, PartialEq, Component)]
#[require(Transform)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize),
    serde(try_from = "SplineDef3d")
)]
pub struct Spline3d(nara_core::spline::Spline3d);

impl Spline3d {
    /// Builds a Catmull–Rom spline. Open endpoints use the tangent of their adjacent chord.
    pub fn try_catmull_rom(
        points: impl AsRef<[Vec3]>,
        kind: CatmullRomKind,
        closed: bool,
    ) -> Result<Self, SplineError> {
        nara_core::spline::Spline3d::try_catmull_rom(points, kind, closed).map(Self)
    }

    /// Joins each knot to the next, adding a final segment back to the first knot when closed.
    pub fn try_bezier(
        knots: impl AsRef<[BezierKnot3d]>,
        closed: bool,
    ) -> Result<Self, SplineError> {
        nara_core::spline::Spline3d::try_bezier(knots, closed).map(Self)
    }

    /// Seeds the initial normal with the projected up hint and rebuilds the frames. The
    /// default hint is +Y. Parallel and zero hints use a deterministic perpendicular axis.
    pub fn try_with_up_hint(self, hint: Vec3) -> Result<Self, SplineError> {
        self.0.try_with_up_hint(hint).map(Self)
    }

    /// Unwraps the underlying pure-math [`nara_core::spline::Spline3d`].
    #[must_use]
    pub fn into_inner(self) -> nara_core::spline::Spline3d {
        self.0
    }
}

impl Deref for Spline3d {
    type Target = nara_core::spline::Spline3d;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<nara_core::spline::Spline3d> for Spline3d {
    fn as_ref(&self) -> &nara_core::spline::Spline3d {
        &self.0
    }
}

impl From<nara_core::spline::Spline3d> for Spline3d {
    fn from(inner: nara_core::spline::Spline3d) -> Self {
        Self(inner)
    }
}

impl From<Spline3d> for nara_core::spline::Spline3d {
    fn from(spline: Spline3d) -> Self {
        spline.0
    }
}

impl TryFrom<SplineDef3d> for Spline3d {
    type Error = SplineError;

    fn try_from(definition: SplineDef3d) -> Result<Self, Self::Error> {
        nara_core::spline::Spline3d::try_from(definition).map(Self)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for Spline3d {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}
