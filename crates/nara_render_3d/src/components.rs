pub use nara_render_core::scene3d::{BaseColorRenderImage, StandardMaterial};
pub use nara_render_data::{
    ImageRef3d, Mesh3d, MorphTargetNames3d, MorphWeightByNameError, Outline3d, ProceduralSky,
    SkinnedMesh, SkinnedMeshError, Skybox, resolve_image_product, set_weight_by_name,
};
pub use nara_scene::components::{AmbientLight, DirectionalLight, PointLight, SpotLight};

#[cfg(test)]
#[path = "../tests/unit/components/tests.rs"]
mod tests;
