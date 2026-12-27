use crate::DevRuntimeProviders;
#[cfg(feature = "ai")]
mod ai;
#[cfg(all(
    feature = "render-data-3d",
    not(any(feature = "scene", feature = "animation", feature = "picking-3d"))
))]
use nara_render_data_3d as _;
use std::sync::Arc;
#[cfg(any(feature = "sprite-anim", feature = "animation"))]
mod animation;
#[cfg(feature = "audio")]
mod audio;
#[cfg(feature = "render-data")]
mod camera_why;
#[cfg(any(feature = "render-data", feature = "net"))]
mod perf;
#[cfg(feature = "net")]
pub use view::{ObservedNetworkTelemetry, publish_network_telemetry};
pub(crate) mod input;
#[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
mod physics;
#[cfg(any(
    feature = "picking-2d",
    feature = "picking-3d",
    all(feature = "render-data", feature = "physics-3d")
))]
mod picking;
#[cfg(feature = "scene")]
mod scene;
#[cfg(feature = "asset")]
mod sync;
#[cfg(feature = "ui-inspect")]
mod ui;
pub(crate) fn install(p: &mut DevRuntimeProviders) {
    #[cfg(feature = "ai")]
    ai::install(p);
    p.input_handler
        .get_or_insert_with(|| Arc::new(input::inject));
    #[cfg(feature = "scene")]
    scene::install(p);
    #[cfg(feature = "asset")]
    sync::install(p);
    #[cfg(feature = "render-data")]
    camera_why::install(p);
    #[cfg(any(feature = "render-data", feature = "net"))]
    perf::install(p);
    #[cfg(feature = "ui-inspect")]
    ui::install(p);
    #[cfg(feature = "audio")]
    audio::install(p);
    #[cfg(any(feature = "sprite-anim", feature = "animation"))]
    animation::install(p);
    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    physics::install(p);
    #[cfg(any(
        feature = "picking-2d",
        feature = "picking-3d",
        all(feature = "render-data", feature = "physics-3d")
    ))]
    picking::install(p);
}
#[cfg(any(
    feature = "scene",
    feature = "render-data",
    feature = "net",
    feature = "ui-inspect",
    feature = "audio",
    any(feature = "sprite-anim", feature = "animation"),
    any(feature = "physics-2d", feature = "physics-3d"),
    any(
        feature = "picking-2d",
        feature = "picking-3d",
        all(feature = "render-data", feature = "physics-3d")
    )
))]
mod view;
