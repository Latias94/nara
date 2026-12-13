//! Navigation recipes and optional 2D contour and 3D geometry baking.

mod recipe;
#[cfg(feature = "bake-3d")]
mod three_d;
#[cfg(feature = "bake-2d")]
mod two_d;

pub use recipe::MAX_NAV_RECIPE_SOURCE_BYTES;
#[cfg(feature = "bake-3d")]
pub use three_d::*;
#[cfg(feature = "bake-2d")]
pub use two_d::{
    NavAreaPolygon2d, NavBake2dContour, NavBake2dError, NavBake2dInput, NavBake2dSettings,
    bake_nav_mesh_2d, register_nav_2d_importer,
};
