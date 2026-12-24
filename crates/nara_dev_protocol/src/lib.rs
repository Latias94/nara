//! Shared contracts for supervised Play, editor IPC, gizmos, and capture tooling.

pub mod capture;
#[cfg(any(unix, windows))]
pub mod dev_channel;
pub mod editor_ipc;
pub mod events;
pub mod external_tool;
pub mod gizmo;
#[cfg(any(unix, windows))]
pub mod local_ipc;
pub mod probe;
pub mod rebuild;
pub mod session_rpc;
pub mod spatial_eval;
pub mod ui_inspect;
#[cfg(any(unix, windows))]
pub mod visual_verification;
