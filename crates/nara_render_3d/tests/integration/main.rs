#[cfg(feature = "wgpu")]
mod atmospheric_sky;
#[cfg(feature = "wgpu")]
mod authored;
#[cfg(feature = "wgpu")]
mod authored_wind;
mod bindless_lowering;
#[cfg(feature = "runtime")]
mod camera;
#[cfg(feature = "wgpu")]
mod camera_presentation;
#[cfg(feature = "wgpu")]
mod camera_selection;
#[cfg(feature = "wgpu")]
mod clusters;
#[cfg(feature = "wgpu")]
mod components;
#[cfg(feature = "wgpu")]
mod culling_rt_launch_criteria;
#[cfg(feature = "wgpu")]
mod ergonomics;
#[cfg(feature = "wgpu")]
mod extract_scaling;
#[cfg(feature = "wgpu")]
mod features;
#[cfg(feature = "wgpu")]
mod geometry;
#[cfg(feature = "wgpu")]
mod gtao;
#[cfg(feature = "wgpu")]
mod lightmap_sh;
#[cfg(all(feature = "wgpu", feature = "shader-reflect"))]
mod material;
#[cfg(feature = "wgpu")]
mod material_msl;
#[cfg(feature = "wgpu")]
mod material_shader_loader;
#[cfg(feature = "wgpu")]
mod model_collision;
#[cfg(feature = "wgpu")]
mod motion_vectors;
#[cfg(all(
    feature = "wgpu",
    feature = "shader-reflect",
    not(target_family = "wasm")
))]
mod multimesh_lod;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
mod parallel_replay;
#[cfg(feature = "wgpu")]
mod pose_ik;
#[cfg(feature = "wgpu")]
mod presented_meshes;
#[cfg(feature = "wgpu")]
mod procedural_geometry;
#[cfg(all(feature = "wgpu", any(unix, windows)))]
mod pso;
#[cfg(feature = "wgpu")]
mod render_contracts;
#[cfg(feature = "wgpu")]
mod selection;
#[cfg(feature = "wgpu")]
mod skin;
#[cfg(feature = "wgpu")]
mod standard_material;
#[cfg(feature = "wgpu")]
mod visibility;
