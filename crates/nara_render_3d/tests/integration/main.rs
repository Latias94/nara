#![cfg(feature = "wgpu")]

#[cfg(not(target_family = "wasm"))]
mod area_cookie;
mod atmospheric_sky;
mod authored_wind;
#[cfg(not(target_family = "wasm"))]
#[path = "../common/mod.rs"]
mod common;
#[cfg(not(target_family = "wasm"))]
mod decal_render_tests;
#[cfg(not(target_arch = "wasm32"))]
mod dynamic_reflection_probe;
#[cfg(not(target_family = "wasm"))]
mod extension_render_tests;
#[cfg(not(target_family = "wasm"))]
mod gtao_render_tests;
mod lightmap_sh;
#[cfg(not(target_family = "wasm"))]
mod low_light_exposure;
#[cfg(not(target_family = "wasm"))]
mod material_shader_hot_reload;
mod model_collision;
mod motion_vectors;
#[cfg(not(target_family = "wasm"))]
mod outline_render_tests;
#[cfg(not(target_family = "wasm"))]
mod pbr_tier2;
mod pose_ik;
mod procedural_geometry;
#[cfg(not(target_family = "wasm"))]
mod shading_render_tests;
#[cfg(not(target_arch = "wasm32"))]
mod temporal_post_process;
#[cfg(not(target_family = "wasm"))]
mod transmissive_shadows;

#[cfg(not(target_family = "wasm"))]
mod material_coverage;
mod presented_meshes;
mod standard_material;
