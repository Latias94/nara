//! Shared viewport snapping, marquee selection, and authoring gestures.

mod gesture;
pub(crate) mod marquee;
mod snap;

pub(crate) use gesture::{GestureTarget, impl_gizmo_selection};
pub use gesture::{GizmoSession, GizmoTransformError};
pub(crate) use snap::scale_factor;
pub use snap::{AngleSnap, GizmoSnap, GridSnap, ScaleSnap};
