//! View-scoped annotations, typed authoring proposals, and renderer-independent diff geometry.

use nara_core::{Aabb3d, Color, EntityUuid, Quat, Ray3d, Vec3};

use crate::DocumentRevision;

mod proposal;
mod query;

pub use nara_dev_protocol::editor_ipc::{ProposalDecisionWire, ProposalOpWire, ProposalStateWire};
pub(crate) use proposal::check_references;
pub use proposal::{
    ProposalDecisionResult, ProposalDiff, ProposalError, ProposalStatus, ProposalStore,
};
pub use query::{
    CapsuleClearanceReport3d, CapsuleProbe3d, ClearanceBlockKind, LocalRaycastHit3d,
    LocalSceneSpatialQuery, NoopSpatialQueryProvider, PlacementChecks, PlacementQuery,
    SpatialQueryProvider, SpatialQueryResult,
};

/// Logical view ID for headless consumers. A renderer can supply its own exact ID type instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RenderViewId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpatialHit {
    pub point: Vec3,
    pub normal: Vec3,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpatialAnnotation<ViewId = RenderViewId> {
    pub view: ViewId,
    pub camera_ray: Ray3d,
    pub hit: Option<SpatialHit>,
    pub document_revision: DocumentRevision,
    pub target: Option<EntityUuid>,
    pub author: String,
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpatialDiffStatus {
    Added,
    Moved,
    Modified,
    Conflict,
}

impl SpatialDiffStatus {
    fn color(self, alpha: f32) -> Color {
        let [red, green, blue] = match self {
            Self::Added => [0.10, 0.85, 0.32],
            Self::Moved => [0.15, 0.65, 1.0],
            Self::Modified => [1.0, 0.68, 0.12],
            Self::Conflict => [1.0, 0.18, 0.22],
        };
        Color::rgba(red, green, blue, alpha)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SpatialDiffBounds {
    AxisAligned(Aabb3d),
    Oriented {
        center: Vec3,
        half_extents: Vec3,
        rotation: Quat,
    },
}

impl SpatialDiffBounds {
    fn corners(self) -> Option<[Vec3; 8]> {
        let bounds = match self {
            Self::AxisAligned(bounds) => bounds,
            Self::Oriented { half_extents, .. } => Aabb3d::new(-half_extents, half_extents)?,
        };
        let min = bounds.min();
        let max = bounds.max();
        let mut points = std::array::from_fn(|index| {
            Vec3::new(
                if index & 1 == 0 { min.x } else { max.x },
                if index & 2 == 0 { min.y } else { max.y },
                if index & 4 == 0 { min.z } else { max.z },
            )
        });
        if let Self::Oriented {
            center, rotation, ..
        } = self
        {
            if !rotation.is_finite() || !rotation.is_normalized() {
                return None;
            }
            points = points.map(|point| center + rotation * point);
        }
        points
            .iter()
            .all(|point| point.is_finite())
            .then_some(points)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SpatialDiffPrimitive {
    Bounds {
        before: Option<SpatialDiffBounds>,
        after: Option<SpatialDiffBounds>,
        status: SpatialDiffStatus,
    },
    Displacement {
        from: Vec3,
        to: Vec3,
        status: SpatialDiffStatus,
    },
    Anchor {
        point: Vec3,
        radius: f32,
        status: SpatialDiffStatus,
    },
}

/// A view key travels with the geometry all the way to the overlay publisher.
#[derive(Debug, Clone, PartialEq)]
pub struct SpatialDiffOverlayPacket<ViewId = RenderViewId> {
    pub view: ViewId,
    pub primitives: Vec<SpatialDiffPrimitive>,
}

pub type SpatialDiffLine = (Vec3, Vec3, Color);

impl<ViewId> SpatialDiffOverlayPacket<ViewId> {
    /// Lowers to the input accepted by `OverlayState3d::update_spatial_diffs` when keyed by
    /// the renderer's `RenderViewId`. Invalid or degenerate geometry emits no such line.
    pub fn into_lines(self) -> (ViewId, Vec<SpatialDiffLine>) {
        let mut lines = Vec::new();
        for primitive in self.primitives {
            primitive.append_lines(&mut lines);
        }
        (self.view, lines)
    }
}

impl SpatialDiffPrimitive {
    fn append_lines(self, lines: &mut Vec<SpatialDiffLine>) {
        let mut line = |from: Vec3, to: Vec3, color| {
            if from.is_finite() && to.is_finite() && from != to {
                lines.push((from, to, color));
            }
        };
        match self {
            Self::Bounds {
                before,
                after,
                status,
            } => {
                for (bounds, alpha) in [(before, 0.5), (after, 1.0)] {
                    let Some(corners) = bounds.and_then(SpatialDiffBounds::corners) else {
                        continue;
                    };
                    let mut seen = [(Vec3::ZERO, Vec3::ZERO); 12];
                    let mut count = 0;
                    for (index, &point) in corners.iter().enumerate() {
                        for axis in [1, 2, 4] {
                            let end = corners[index | axis];
                            if index & axis == 0
                                && point != end
                                && !seen[..count].iter().any(|&(from, to)| {
                                    (from == point && to == end) || (from == end && to == point)
                                })
                            {
                                seen[count] = (point, end);
                                count += 1;
                                line(point, end, status.color(alpha));
                            }
                        }
                    }
                }
            }
            Self::Displacement { from, to, status } => {
                let delta = to.as_dvec3() - from.as_dvec3();
                let Some(direction) = delta.try_normalize() else {
                    return;
                };
                let head = delta.length() * 0.15;
                let color = status.color(1.0);
                line(from, to, color);
                let (tangent, bitangent) = direction.any_orthonormal_pair();
                for axis in [tangent, bitangent] {
                    for side in [-0.5, 0.5] {
                        let end = to.as_dvec3() - head * direction + (head * side) * axis;
                        line(to, end.as_vec3(), color);
                    }
                }
            }
            Self::Anchor {
                point,
                radius,
                status,
            } => {
                if !radius.is_finite() || radius <= 0.0 {
                    return;
                }
                for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
                    let offset = radius * axis;
                    line(point - offset, point + offset, status.color(1.0));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
