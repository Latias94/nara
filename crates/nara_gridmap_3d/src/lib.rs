#![forbid(unsafe_code)]
//! Deterministic, Y-up 3D level editing and backend-independent chunk geometry.
//! Coordinates identify the minimum corner of each cell. Box edits include both endpoints.

#[cfg(feature = "runtime")]
mod autotile;
#[cfg(feature = "runtime")]
mod bake;
#[cfg(feature = "runtime")]
mod coord;
#[cfg(feature = "runtime")]
mod map;
#[cfg(feature = "runtime")]
mod palette;
#[cfg(feature = "runtime")]
mod patch;
#[cfg(feature = "runtime")]
mod schema;

#[cfg(feature = "runtime")]
pub mod prelude {
    pub use crate::{
        autotile::*,
        bake::*,
        coord::*,
        map::*,
        palette::*,
        patch::*,
        schema::{GRIDMAP_3D_PLUGIN_ID, GridMap3dPlugin},
    };
}
#[cfg(feature = "runtime")]
pub use prelude::*;
