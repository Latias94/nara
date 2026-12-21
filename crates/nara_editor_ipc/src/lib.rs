//! Headless Spatial AI proposals and the Editor Control IPC server.

#![forbid(unsafe_code)]

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod editor_ipc;
#[cfg(feature = "server")]
pub mod spatial_ai;
