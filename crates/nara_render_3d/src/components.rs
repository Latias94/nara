pub use nara_render_data_3d::{
    Mesh3d, MorphTargetNames3d, MorphWeightByNameError, Outline3d, ProceduralSky, SkinnedMesh,
    SkinnedMeshError, Skybox, resolve_image_product, set_weight_by_name,
};
pub use nara_scene::components::{AmbientLight, DirectionalLight, PointLight, SpotLight};

/// Couple a batch's terminal fade to another batch's final replacement level.
/// Both batches must share placement, instance order and distance settings.
#[derive(Clone, Copy, Debug, nara_ecs::Component)]
pub struct MultiMeshDistanceLink(pub nara_ecs::Entity);

/// Conservative model-space envelope shared by the parts of a compound instance.
#[derive(Clone, Copy, Debug, nara_ecs::Component)]
pub struct MultiMeshLodBounds(pub nara_core::Aabb3d);

/// Immutable product set for a baked terminal replacement. The small quad and
/// descriptor identify the bake without keeping either large atlas resident.
#[derive(Clone, Debug, nara_ecs::Component)]
pub struct MultiMeshImpostorRevision {
    pub mesh: std::sync::Arc<nara_asset::model::MeshAsset>,
    pub material: std::sync::Arc<nara_asset::model::Material3dAsset>,
    pub shader_digest: [u8; 32],
    pub images: [nara_asset::image::ImageContentHash; 2],
}
