//! Shared viewport snapping, marquee selection, and authoring gestures.

#[cfg(feature = "authoring")]
mod gesture;
pub(crate) mod marquee;
mod snap;

#[cfg(feature = "authoring")]
pub(crate) use gesture::{GestureTarget, impl_gizmo_selection};
#[cfg(feature = "authoring")]
pub use gesture::{GizmoSession, GizmoTransformError};
pub(crate) use snap::scale_factor;
pub use snap::{AngleSnap, GizmoSnap, GridSnap, ScaleSnap};
