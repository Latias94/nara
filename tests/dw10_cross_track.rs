//! Game-owned victory sequence across optional platform, media and profiler services.
#![cfg(all(
    any(
        feature = "runtime-window",
        all(feature = "platform-mock", feature = "runtime-core")
    ),
    any(windows, target_os = "linux", target_os = "macos")
))]

#[path = "dw10_cross_track/cloud_conflict.rs"]
mod cloud_conflict;
#[path = "dw10_cross_track/fixture.rs"]
mod fixture;
#[path = "dw10_cross_track/integrated_session.rs"]
mod integrated_session;
#[path = "dw10_cross_track/media_clock.rs"]
mod media_clock;
#[path = "dw10_cross_track/overlay_pause.rs"]
mod overlay_pause;
#[path = "dw10_cross_track/rollback_achievement.rs"]
mod rollback_achievement;
#[path = "dw10_cross_track/telemetry.rs"]
mod telemetry;
#[cfg(feature = "runtime-window")]
#[path = "dw10_cross_track/video_gpu.rs"]
mod video_gpu;
