//! Supervised Play and Live Edit for native Nara projects.

#![forbid(unsafe_code)]

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod play;
