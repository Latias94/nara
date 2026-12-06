use nara_core::EntityUuid;
use nara_scene::authoring::{AuthoringSpatialSnapshot, SceneDocument, SpatialSnapshotEntity};

/// A missing backend, unresolved geometry or unsupported query must be reported as unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpatialQueryResult {
    Clear,
    Conflict { detail: String },
    Unknown { reason: String },
}

/// The candidate placement and the immutable projected scenes on either side of the edit.
#[derive(Clone, Copy)]
pub struct PlacementQuery<'a> {
    pub entity: &'a SpatialSnapshotEntity,
    pub before: &'a AuthoringSpatialSnapshot,
    pub proposed: &'a AuthoringSpatialSnapshot,
    /// Projected component data, including changes to geometry at an unchanged pose.
    pub before_scene: &'a SceneDocument,
    pub proposed_scene: &'a SceneDocument,
}

/// Host-supplied spatial checks. Implementations serve the editor tick from local data.
pub trait SpatialQueryProvider: Send + Sync {
    fn support(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult;
    fn overlap(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult;
    fn reachability(&self, placement: PlacementQuery<'_>) -> SpatialQueryResult;
}

#[derive(Default)]
pub struct NoopSpatialQueryProvider;

impl SpatialQueryProvider for NoopSpatialQueryProvider {
    fn support(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
        SpatialQueryResult::Unknown {
            reason: "no support geometry provider".into(),
        }
    }

    fn overlap(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
        SpatialQueryResult::Unknown {
            reason: "no collision geometry provider".into(),
        }
    }

    fn reachability(&self, _: PlacementQuery<'_>) -> SpatialQueryResult {
        SpatialQueryResult::Unknown {
            reason: "no navmesh provider".into(),
        }
    }
}

/// Check results for one entity in the candidate projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacementChecks {
    pub entity: EntityUuid,
    pub support: SpatialQueryResult,
    pub overlap: SpatialQueryResult,
    pub reachability: SpatialQueryResult,
}

impl PlacementChecks {
    pub(super) fn results(&self) -> [&SpatialQueryResult; 3] {
        [&self.support, &self.overlap, &self.reachability]
    }
}
