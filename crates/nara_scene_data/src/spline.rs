//! Validated cubic splines for paths, steering, and orientation.
//!
//! Normalized parameters give each segment the same share of `[0, 1]`. Arc-length sampling
//! follows the curve at constant speed. Open splines clamp to their endpoints, and closed
//! splines wrap at the seam. Bézier corners and reversing cusps have one-sided tangents.

mod follower;
mod planar;
#[cfg(feature = "schema")]
mod schema;
mod spatial;

pub use follower::{CorridorGrant, CorridorInterlock, SplineAdvanceResult, SplineFollower3d};
pub use nara_core::spline::{
    BezierKnot2d, BezierKnot3d, CatmullRomKind, ClosestSplinePoint2d, ClosestSplinePoint3d,
    SplineDef2d, SplineDef3d, SplineError, SplineFrame3d, SplineSample2d,
};
pub use planar::Spline2d;
pub use spatial::Spline3d;
