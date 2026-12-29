//! Host-owned integration proofs across independently optional runtime crates.

#[cfg(all(
    feature = "audio",
    feature = "runtime-ui",
    feature = "dev-agent",
    any(windows, target_os = "linux", target_os = "macos")
))]
#[path = "dw9_cross_track/observe.rs"]
mod observe;

#[cfg(all(feature = "net-rollback", feature = "audio"))]
#[path = "dw9_cross_track/rollback.rs"]
mod rollback;

#[cfg(all(feature = "net-rollback", feature = "audio", feature = "scene-cooked"))]
#[path = "dw9_cross_track/timeline.rs"]
mod timeline;

#[cfg(all(feature = "runtime-ui", feature = "narrative", feature = "content"))]
#[path = "dw9_cross_track/dialogue.rs"]
mod dialogue;

#[cfg(all(feature = "audio", feature = "runtime-window"))]
#[path = "dw9_cross_track/shipping.rs"]
mod shipping;

#[cfg(all(
    feature = "presentation-ui",
    feature = "ui-source",
    feature = "dev-agent",
    any(windows, target_os = "linux", target_os = "macos")
))]
#[path = "dw9_cross_track/lifecycle_gpu.rs"]
mod lifecycle_gpu;
