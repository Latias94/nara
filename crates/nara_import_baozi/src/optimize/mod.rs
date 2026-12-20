mod convex;
pub(crate) mod qem;
mod vertex_cache;
mod vhacd;

pub use qem::{AutoLodSpec, simplify_mesh_qem};
pub use vertex_cache::{
    GeometryOptimizationError, average_cache_miss_ratio, optimize_mesh_vertex_cache,
    optimize_mesh_vertex_cache_with_reorder,
};
pub use vhacd::{VhacdSettings, vhacd_decompose_mesh};
pub(crate) use vhacd::{mesh_triangles, vhacd_decompose_triangles};

pub use nara_asset::convex_hull::{
    ConvexHull3d, ConvexHullSetAsset, convex_collision_kind, convex_collision_product,
    decode_convex_hulls,
};

use nara_asset::AssetProductRef;

/// Derives the Auto-LOD product for a mesh and its zero-based entry in `geometry.auto_lod`.
#[must_use]
pub fn lod_mesh_product(mesh: AssetProductRef, level: usize) -> AssetProductRef {
    AssetProductRef::named(mesh.source_id(), &format!("{mesh}:lod:{level}"))
        .expect("nonempty LOD product name")
}

#[cfg(test)]
mod tests;
