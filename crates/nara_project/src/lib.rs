//! Project workflow and supervised Play for code-first Nara games.

pub use nara_manifest::{EditorPlayMode, ProjectManifest, ProjectPaths};

#[cfg(all(
    feature = "workflow",
    any(target_os = "linux", target_os = "macos", windows)
))]
mod bounded_json;

#[cfg(all(
    feature = "workflow",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub mod dev_session;

#[cfg(all(
    feature = "workflow",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub mod workflow;

#[cfg(all(
    feature = "workflow",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub use workflow::AuthoringSession;
