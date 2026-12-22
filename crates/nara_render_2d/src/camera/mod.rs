//! Flat camera view preparation and extraction.

mod extract;
pub mod parallax;
pub use extract::{FLAT_VIEW_PLUGIN_ID, FlatViewPlugin, FlatViewSet, PreparedFlatViews};
pub use nara_render_data::{
    Camera, CameraPipeline, CameraProjection, ParallaxLayer2d, PixelArtPreset2d,
};
