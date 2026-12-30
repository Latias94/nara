#![forbid(unsafe_code)]

//! Navigation mesh construction for Cook, authoring tools, and applications that bake at runtime.
//!
//! Enable `2d` for contour and tilemap baking, `3d` for standalone and tiled Recast, or
//! `physics-3d` for 3D scene recipes and collider geometry.

#[cfg(any(feature = "2d", feature = "3d"))]
pub mod bake;

#[cfg(any(feature = "2d", feature = "3d"))]
pub use bake::*;

/// Common inputs and entry points for the selected navigation bakers.
pub mod prelude {
    #[cfg(feature = "3d")]
    pub use crate::{
        GridMapNavSnapshot, GridMapNavTileBaker, NavBake3dGeometry, NavBake3dSettings,
        NavBakeError, NavBakeRegion, RerecastTileBaker,
    };
    #[cfg(feature = "2d")]
    pub use crate::{
        NavAreaPolygon2d, NavBake2dError, NavBake2dInput, NavBake2dSettings, bake_nav_mesh_2d,
    };
}
