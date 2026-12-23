//! Project workflow and supervised Play for code-first Nara games.

pub use nara_manifest::{EditorPlayMode, ProjectManifest, ProjectPaths};

#[cfg(feature = "capture-evidence")]
pub mod capture_evidence;

#[cfg(all(
    feature = "workflow",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub mod play;

#[cfg(all(
    feature = "workflow",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub use nara_dev_session as dev_session;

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
