#![forbid(unsafe_code)]
#![cfg(feature = "runtime")]
//! Y-up grids. Cube coordinates name minimum corners. Boxes include both endpoints.
mod bake;
mod cell;
mod chunk;
mod collision;
mod coord;
mod digest;
mod dual_grid;
mod geometry;
mod hex;
mod map;
mod mesh_builder;
mod occlusion;
mod orientation;
mod palette;
mod patch;
mod raycast;
mod resolve;
mod schema;
mod snapshot;
mod tactical;
pub mod prelude {
    pub use crate::{
        bake::*,
        cell::*,
        chunk::*,
        collision::*,
        coord::*,
        dual_grid::*,
        geometry::*,
        hex::*,
        map::*,
        occlusion::*,
        orientation::*,
        palette::*,
        patch::*,
        raycast::*,
        resolve::*,
        schema::{GRIDMAP_3D_PLUGIN_ID, GridMap3dPlugin},
        snapshot::*,
        tactical::*,
    };
}
pub use prelude::*;
// The same portable mesh contract used by GridChunkMesh3d and its adapters.
pub use nara_asset::model::{MeshAsset, MeshAttributes};
