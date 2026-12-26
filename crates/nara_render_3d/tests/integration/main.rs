#![cfg(feature = "wgpu")]

#[cfg(not(target_family = "wasm"))]
mod area_cookie;
mod atmospheric_sky;
mod authored_wind;
mod camera_presentation;
#[cfg(not(target_family = "wasm"))]
#[path = "../common/mod.rs"]
mod common;
mod culling_rt_launch_criteria;
#[cfg(not(target_arch = "wasm32"))]
mod dynamic_reflection_probe;
mod ergonomics;
#[cfg(not(target_family = "wasm"))]
mod extension_render_tests;
mod extract_scaling;
#[cfg(not(target_family = "wasm"))]
mod gtao_render_tests;
mod lightmap_sh;
#[cfg(not(target_family = "wasm"))]
mod low_light_exposure;
#[cfg(all(not(target_family = "wasm"), feature = "shader-reflect"))]
mod material_shader_hot_reload;
mod model_collision;
mod motion_vectors;
#[cfg(not(target_family = "wasm"))]
mod outline_render_tests;
#[cfg(not(target_family = "wasm"))]
mod pbr_tier2;
mod pose_ik;
mod previsibility_fields;
mod procedural_geometry;
#[cfg(not(target_family = "wasm"))]
mod shading_render_tests;
#[cfg(not(target_family = "wasm"))]
mod skinned_multi_mesh_gpu;
#[cfg(not(target_family = "wasm"))]
mod static_csm_cache_gpu;
#[cfg(not(target_family = "wasm"))]
mod transmissive_shadows;

#[cfg(not(target_family = "wasm"))]
mod material_coverage;
#[cfg(not(target_family = "wasm"))]
mod mtoon_render_tests;
mod presented_meshes;
mod standard_material;
mod visibility;
