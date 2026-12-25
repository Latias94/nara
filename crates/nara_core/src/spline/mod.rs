//! Validated cubic splines for paths, steering, and orientation.
//!
//! Normalized parameters give each segment the same share of `[0, 1]`. Arc-length sampling
//! follows the curve at constant speed. Open splines clamp to their endpoints, and closed
//! splines wrap at the seam. Bézier corners and reversing cusps have one-sided tangents.
#![forbid(unsafe_code)]

use std::{error::Error, fmt};

mod cubic;
mod curve;
mod frames;
mod planar;
mod spatial;
#[cfg(test)]
mod tests;

pub use planar::{BezierKnot2d, ClosestSplinePoint2d, Spline2d, SplineDef2d, SplineSample2d};
pub use spatial::{BezierKnot3d, ClosestSplinePoint3d, Spline3d, SplineDef3d, SplineFrame3d};

/// Parameter spacing used to compute Catmull–Rom knot tangents.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CatmullRomKind {
    #[default]
    Centripetal,
    Uniform,
    Chordal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SplineError {
    InsufficientPoints { minimum: usize, actual: usize },
    InsufficientDistinctPoints,
    NonFinitePoint { index: usize },
    NonFiniteUpHint,
    DuplicateConsecutivePoints { first: usize, second: usize },
    ZeroLengthSegment { segment: usize },
    OutOfRange,
}

impl fmt::Display for SplineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsufficientPoints { minimum, actual } => write!(
                formatter,
                "spline needs at least {minimum} control points or knots, got {actual}"
            ),
            Self::InsufficientDistinctPoints => formatter.write_str(
                "closed Catmull–Rom splines need at least three distinct control points",
            ),
            Self::NonFinitePoint { index } => {
                write!(formatter, "control point or handle at index {index} is nonfinite")
            }
            Self::NonFiniteUpHint => {
                formatter.write_str("the initial frame's up hint is nonfinite")
            }
            Self::DuplicateConsecutivePoints { first, second } => write!(
                formatter,
                "Catmull–Rom control points {first} and {second} coincide"
            ),
            Self::ZeroLengthSegment { segment } => {
                write!(formatter, "spline segment {segment} has zero arc length")
            }
            Self::OutOfRange => formatter.write_str(
                "the spline's geometry, derivatives, or arc length cannot be represented at f32 precision",
            ),
        }
    }
}

impl Error for SplineError {}

// Both public types delegate the dimension-independent sampling operations to Curve.
macro_rules! impl_sampling {
    ($vec:ty, $project:expr) => {
        #[must_use]
        pub fn segment_count(&self) -> usize {
            self.curve.segments.len()
        }

        #[must_use]
        pub const fn is_closed(&self) -> bool {
            self.curve.closed
        }

        #[must_use]
        pub fn total_length(&self) -> f32 {
            self.curve.total_length()
        }

        #[must_use]
        pub fn sample_position(&self, t: f32) -> $vec {
            ($project)(self.curve.position(t))
        }

        /// First derivative with respect to the normalized whole-spline parameter.
        #[must_use]
        pub fn sample_velocity(&self, t: f32) -> $vec {
            ($project)(self.curve.velocity(t))
        }

        /// Second derivative with respect to the normalized whole-spline parameter.
        #[must_use]
        pub fn sample_acceleration(&self, t: f32) -> $vec {
            ($project)(self.curve.acceleration(t))
        }

        /// Unit direction of travel, with a one-sided direction at stationary points.
        #[must_use]
        pub fn sample_tangent(&self, t: f32) -> $vec {
            ($project)(self.curve.tangent(t))
        }

        #[must_use]
        pub fn t_to_distance(&self, t: f32) -> f32 {
            self.curve.t_to_distance(t)
        }

        #[must_use]
        pub fn distance_to_t(&self, distance: f32) -> f32 {
            self.curve.distance_to_t(distance)
        }

        #[must_use]
        pub fn sample_at_distance(&self, distance: f32) -> $vec {
            ($project)(self.curve.position_at_distance(distance))
        }

        /// Samples equal arc-length intervals. Closed splines omit the duplicate seam point.
        #[must_use]
        pub fn sample_uniform_points(&self, count: usize) -> Vec<$vec> {
            self.curve.uniform_points(count).map($project).collect()
        }

        /// Subdivides each segment until its control hull fits the chord tolerance or reaches
        /// the requested depth, capped at 16. Closed polylines repeat their first point at the end.
        #[must_use]
        pub fn sample_adaptive_polyline(
            &self,
            max_chord_error: f32,
            max_subdivisions: u32,
        ) -> Vec<$vec> {
            self.curve
                .adaptive_polyline(max_chord_error, max_subdivisions, $project)
        }
    };
}

use impl_sampling;
