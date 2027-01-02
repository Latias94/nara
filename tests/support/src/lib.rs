//! Keep cooked and instrumented test dependencies out of headless profiles.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

#[cfg(any(feature = "scene-cook", feature = "cross-track", feature = "gameplay"))]
pub use nara_cook;
#[cfg(any(feature = "scene-cook", feature = "cross-track"))]
pub use nara_editor_core;
#[cfg(feature = "scene-cook")]
pub use nara_manifest;
#[cfg(any(feature = "desktop-gpu", feature = "video-gpu"))]
pub use nara_render_host;
#[cfg(any(feature = "cross-track", feature = "gameplay"))]
pub use {nara_app, nara_dev_runtime, nara_input, nara_net, nara_save};
#[cfg(feature = "gameplay")]
pub use {nara_asset, nara_core, nara_ecs, nara_gameplay, nara_reflect};
#[cfg(feature = "cross-track")]
pub use {nara_platform, nara_project, nara_telemetry, nara_video, nara_video_render, serde_json};
#[cfg(feature = "video-gpu")]
pub use {nara_render_core, nara_ui, wgpu};
