//! Keep cooked and instrumented test dependencies out of headless profiles.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

#[cfg(feature = "scene-cook")]
pub use nara_manifest;
#[cfg(feature = "cross-track")]
pub use {
    nara_app, nara_dev_runtime, nara_input, nara_net, nara_platform, nara_project, nara_save,
    nara_telemetry, nara_video, nara_video_render, serde_json,
};
#[cfg(any(feature = "scene-cook", feature = "cross-track"))]
pub use {nara_cook, nara_editor_core};
#[cfg(feature = "desktop")]
pub use {nara_render_core, nara_render_host, nara_ui, wgpu};
