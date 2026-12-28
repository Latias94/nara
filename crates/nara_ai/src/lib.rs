//! Deterministic gameplay AI. Observation data is separate from simulation state.
//!
//! Install AiPlugin (or AiPlugins to list the overlay separately in the rollback
//! audit). Install the asset plugin first when loading cooked AI products. Create
//! AiRuntime from a shared brain, attach the desired extensions and call capture
//! before inserting the configured resource into the App. Spawn AiAgent components
//! with stable IDs. Project AiReadView and AiInputs before AiSet each tick, including
//! replay. Consume committed slots and effects in GameplayIntent.
//!
//! Snapshot capacity counts all concurrently held anchors, including the current
//! publication. Reserve a spare for the next tick and size upstream tile and page
//! pools for the same retention window. Recapture after out-of-band edits. A failed
//! transition must be restored from a clean anchor before replaying inputs.
#![forbid(unsafe_code)]

// Expose the same ID, configuration and table types used at the plugin boundary.
#[cfg(feature = "runtime")]
pub use krisix;
#[cfg(feature = "crowd")]
pub use krisix_crowd;
#[cfg(feature = "htn")]
pub use krisix_htn;
#[cfg(feature = "spatial")]
pub use krisix_spatial;

#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "runtime")]
pub use runtime::*;
#[cfg(feature = "runtime")]
mod observation;
#[cfg(feature = "runtime")]
pub use observation::*;
#[cfg(feature = "runtime")]
mod checkpoint;
#[cfg(feature = "runtime")]
pub use checkpoint::*;
#[cfg(feature = "runtime")]
mod plugin;
#[cfg(feature = "runtime")]
pub use plugin::*;
#[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
mod nav_bridge;
#[cfg(feature = "htn")]
mod planning;
#[cfg(feature = "spatial")]
mod spatial;
#[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
pub use nav_bridge::*;
#[cfg(feature = "spatial")]
pub use spatial::*;
#[cfg(feature = "crowd")]
mod crowd;
#[cfg(feature = "crowd")]
pub use crowd::*;
#[cfg(feature = "cooked")]
mod bundle;
#[cfg(feature = "cooked")]
pub use bundle::*;
#[cfg(feature = "debug-draw")]
mod overlay;
#[cfg(feature = "runtime")]
mod portable;
#[cfg(feature = "runtime")]
pub use portable::AiSnapshot;
#[cfg(all(test, feature = "runtime"))]
mod tests;
