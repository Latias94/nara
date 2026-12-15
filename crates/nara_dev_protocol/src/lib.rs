//! Shared contracts for supervised Play, editor IPC, gizmos, and capture tooling.

#[cfg(any(unix, windows))]
pub mod dev_channel;
pub mod editor_ipc;
pub mod external_tool;
pub mod gizmo;
#[cfg(any(unix, windows))]
pub mod local_ipc;
#[cfg(any(unix, windows))]
pub mod visual_verification;
