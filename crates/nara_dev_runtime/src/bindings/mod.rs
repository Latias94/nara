// Explicit field selection keeps diagnostics independent of producer serialization and Debug.
macro_rules! diagnostic_fields {
    ($value:expr; $($field:ident),+ $(,)?) => {{
        let value = &$value;
        serde_json::json!({ $((stringify!($field)): value.$field),+ })
    }};
}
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
pub(crate) mod faults;
pub(crate) mod input;
pub(crate) mod lifecycle;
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
    p.causal_views
        .entry(view::CausalDomain::Input)
        .or_insert_with(|| Arc::new(input::observe));
    p.causal_views
        .entry(view::CausalDomain::Lifecycle)
        .or_insert_with(|| Arc::new(lifecycle::observe));
    #[cfg(feature = "ai")]
    ai::install(p);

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
pub(crate) mod view;
