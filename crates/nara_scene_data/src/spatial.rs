//! Local spatial components and their derived world-space values.

mod affine;
mod audio3d;
mod frustum;
mod large_world;
mod morph_weights3d;
mod origin;
mod plugin;
mod propagation;
mod render_order;
mod transform;
pub mod wind3d;

pub use affine::{affine_in_path, daffine_in_path, double_trs, resolve_world_daffine};
pub use audio3d::{
    AudioDopplerSettings, AudioListener3d, AudioListenerPoses3d, AudioReverbZone3d,
    AudioVelocity3d, SpatialAudio3d,
};
pub use frustum::{Frustum, ViewVisibility};
pub use glam::{DAffine3, EulerRot};
pub use large_world::{
    FloatingOrigin3d, FloatingOriginSettings3d, PersistentPlacementId, RegionId, StreamingSource3d,
    StreamingVolume3d, StreamingVolumeShape3d, WorldOriginOffset3d, WorldPartitionBounds3d,
    WorldPartitionCell, WorldPartitionCellSource, WorldPartitionGrid, WorldPartitionGridSource,
    WorldPoint3d,
};
pub use morph_weights3d::MorphWeights3d;
pub use nara_core::{Aabb3d, BoundingSphere};
pub use nara_ecs::{ChildOf, Children};
pub use origin::{
    OriginExempt, OriginRebaseRefreshAttachments, SpatialRoots, WorldOriginRebase,
    WorldOriginRebaseEvent, WorldOriginRebasePoses3d, WorldOriginRebaseSet,
    has_valid_origin_domain, is_origin_exempt,
};
pub use plugin::{
    OriginRebaseHandlerSet, SPATIAL_PLUGIN_ID, SpatialConsumerSet, SpatialExtractSet,
    SpatialFixedSet, SpatialPlugin, SpatialRestoreSet, SpatialSet, SpatialTaskSet,
};
pub use propagation::{
    SpatialPropagation, effective_sub_order_2d, has_valid_spatial_ancestry, hierarchy_into,
    local_affine, propagate_dirty_entities, propagate_spatial, register_spatial,
};
pub use render_order::{GlobalRenderOrder2d, RenderOrder2d};
pub use transform::{GlobalTransform, StaticTransform, Transform};
pub use wind3d::{
    EnvironmentFrame3d, EnvironmentHistory3d, SurfaceAccumulationTargets3d, WindPhase3d,
    WorldWind3d,
};

use nara_ecs::Component;

/// Double-precision parent-relative affine supplied by an attachment solver.
/// Propagation uses this in preference to the editable TRS while the solver owns the pose.
/// Remove it when the attachment no longer resolves.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[component(summary_tick)]
#[require(Transform)]
pub struct SpatialAffineOverride(pub DAffine3);

/// An entity's local visibility policy.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[component(summary_tick)]
#[require(InheritedVisibility)]
pub enum Visibility {
    /// Use the parent's effective visibility, or visible for a root.
    #[default]
    Inherited,
    /// Make the entity visible regardless of its parent's effective visibility.
    Visible,
    /// Hide the entity regardless of its parent's effective visibility.
    Hidden,
}

/// Effective visibility through the hierarchy, maintained during spatial propagation.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct InheritedVisibility(bool);

impl InheritedVisibility {
    pub const VISIBLE: Self = Self(true);
    pub const HIDDEN: Self = Self(false);

    #[must_use]
    pub const fn get(self) -> bool {
        self.0
    }
}

impl Default for InheritedVisibility {
    fn default() -> Self {
        Self::VISIBLE
    }
}
