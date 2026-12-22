//! Cargo unifies dev dependencies for the entire test target. Keep the native
//! authoring stack exclusive to integration tests that exercise scene cooking.
#![cfg(all(
    feature = "scene-cook",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub use {nara_cook, nara_editor_core, nara_editor_play, nara_manifest};
