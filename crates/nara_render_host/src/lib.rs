//! Desktop/WebGPU window presentation, surface lifecycle, offscreen runner, and PNG encoding.

mod startup;
pub use startup::{StartupPhase, StartupProgress};

#[cfg(all(
    feature = "winit",
    any(
        all(target_arch = "wasm32", target_os = "unknown"),
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )
))]
pub mod desktop;

#[cfg(all(
    feature = "dev-runtime",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub mod dev_launch;
#[cfg(all(feature = "offscreen", not(target_family = "wasm")))]
pub mod offscreen;
#[cfg(all(feature = "offscreen", not(target_family = "wasm")))]
pub use offscreen::*;

#[cfg(feature = "png")]
pub mod png;
#[cfg(all(feature = "png", not(target_family = "wasm")))]
pub use png::write_rgba8_png;
#[cfg(feature = "png")]
pub use png::{ReadbackError, encode_rgba8_png};

#[cfg(all(
    feature = "winit",
    any(
        not(target_family = "wasm"),
        all(target_arch = "wasm32", target_os = "unknown")
    )
))]
pub mod surface;
#[cfg(all(
    feature = "winit",
    any(
        not(target_family = "wasm"),
        all(target_arch = "wasm32", target_os = "unknown")
    )
))]
pub use surface::{
    DesktopSurface, SurfaceAcquisition, SurfaceError, SurfaceFrame, SurfaceFrameView,
};

#[cfg(all(test, feature = "winit", not(target_family = "wasm")))]
#[path = "../tests/support"]
mod test_support {
    pub(crate) use nara_render_core as render_core;

    #[allow(dead_code)]
    pub(crate) mod gpu;
}
