//! Navigation recipes and optional 2D contour and 3D geometry baking.

#[cfg(any(feature = "2d", feature = "physics-3d"))]
mod recipe;
#[cfg(feature = "3d")]
mod three_d;
#[cfg(feature = "2d")]
mod two_d;

#[cfg(any(feature = "2d", feature = "physics-3d"))]
pub use recipe::MAX_NAV_RECIPE_SOURCE_BYTES;
#[cfg(feature = "3d")]
pub use three_d::*;
#[cfg(feature = "2d")]
pub use two_d::{
    NavAreaPolygon2d, NavBake2dContour, NavBake2dError, NavBake2dGrid, NavBake2dInput,
    NavBake2dSettings, bake_nav_mesh_2d, register_nav_2d_importer,
};
