#![forbid(unsafe_code)]
//! Scene authoring documents, component schemas, and headless spatial propagation.

/// Largest supported source scene or prefab document, in bytes.
pub const MAX_SOURCE_DOCUMENT_BYTES: usize = 64 * 1024 * 1024;

#[cfg(any(feature = "authoring", feature = "cooked"))]
mod animation_targets;
#[cfg(feature = "authoring")]
#[path = "."]
mod documents {
    pub mod authoring;
}

/// Compact source documents and schema migration transactions.
#[cfg(feature = "authoring")]
pub mod authoring {
    pub mod migration;

    pub use crate::documents::authoring::*;
    pub use migration::*;
}
#[cfg(feature = "schema")]
pub mod components;
mod easing;
mod entity_identity;
mod lifecycle;
mod name;
#[cfg(any(feature = "authoring", feature = "cooked"))]
pub mod prefab_identity;
#[cfg(feature = "schema")]
pub mod render_assets;
pub mod spatial;
pub mod spline;

#[cfg(any(feature = "authoring", feature = "cooked"))]
pub use animation_targets::AnimationTargetBindings;
#[cfg(feature = "runtime")]
pub use animation_targets::AnimationTargetScope;
#[cfg(feature = "authoring")]
pub use authoring::{
    PrefabConflictReason, PrefabOverride, PrefabOverrideOutcome, PrefabReconcileReport,
    PrefabThreeWayConflict, reconcile_prefab_overrides,
};
pub use easing::Easing;
pub use entity_identity::{EntityIdentity, EntityOrderKey};
pub use lifecycle::{DespawnAfter, RetainExpiredFixedEntities, Tags};
pub use name::Name;
pub use nara_app::SpatialDiscontinuity;
pub use spatial::{
    PersistentPlacementId, RegionId, SPATIAL_PLUGIN_ID, SpatialPlugin, SpatialSet, Visibility,
};
pub use spline::{CorridorGrant, CorridorInterlock, SplineAdvanceResult, SplineFollower3d};
