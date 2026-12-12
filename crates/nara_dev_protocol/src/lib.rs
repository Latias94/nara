//! Wire contracts and native transports for supervised Play, editor IPC, and capture tooling.

#[cfg(any(unix, windows))]
pub mod dev_channel;
pub mod editor_ipc;
#[cfg(any(unix, windows))]
pub mod visual_verification;
