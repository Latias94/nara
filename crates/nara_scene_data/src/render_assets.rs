use std::sync::Arc;

use nara_asset::{AssetProductRef, AssetSlot, Handle, model::MeshAsset};
use nara_ecs::Component;
use nara_reflect::Schema;

use crate::spatial::Transform3d;

mod standard_material;
pub use standard_material::StandardMaterial;

/// Geometry for a mesh entity. The scene format stores an exact mesh product reference.
#[derive(Debug, Clone, PartialEq, Eq, Component, Schema)]
#[require(Transform3d)]
#[schema(id = "nara.Mesh3d", version = 1, alias = "Mesh 3D", transparent)]
pub struct Mesh3d(pub AssetSlot<MeshAsset>);

impl Mesh3d {
    /// Shares existing geometry or takes ownership of a new mesh.
    #[must_use]
    pub fn from_mesh(mesh: impl Into<Arc<MeshAsset>>) -> Self {
        Self(AssetSlot::inline(mesh))
    }

    pub const fn product(reference: AssetProductRef) -> Self {
        Self(AssetSlot::product(reference))
    }

    pub const fn handle(handle: Handle<MeshAsset>) -> Self {
        Self(AssetSlot::handle(handle))
    }
}

impl From<MeshAsset> for Mesh3d {
    fn from(mesh: MeshAsset) -> Self {
        Self::from_mesh(mesh)
    }
}

impl From<Arc<MeshAsset>> for Mesh3d {
    fn from(mesh: Arc<MeshAsset>) -> Self {
        Self::from_mesh(mesh)
    }
}
