mod collision;
mod convex;
mod qem;
mod vertex_cache;
mod vhacd;

pub use qem::{AutoLodSpec, simplify_mesh_qem};
pub use vertex_cache::{
    GeometryOptimizationError, average_cache_miss_ratio, optimize_mesh_vertex_cache,
};
pub use vhacd::{VhacdSettings, vhacd_decompose_mesh};

use nara_asset::AssetProductRef;

/// Derives the Auto-LOD product for a mesh and its zero-based entry in `geometry.auto_lod`.
#[must_use]
pub fn lod_mesh_product(mesh: AssetProductRef, level: usize) -> AssetProductRef {
    AssetProductRef::named(mesh.source_id(), &format!("{mesh}:lod:{level}"))
        .expect("nonempty LOD product name")
}

#[cfg(test)]
mod tests;
pub(crate) use collision::encode_convex_hulls;
pub use collision::{convex_collision_kind, convex_collision_product, decode_convex_hulls};
pub use convex::ConvexHull3d;
