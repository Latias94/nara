#![cfg(all(feature = "wgpu", not(target_family = "wasm")))]

mod area_cookie;
mod atmospheric_sky;
mod auto_exposure;
mod clusters;
#[path = "../common/mod.rs"]
mod common;
mod compute_only;
mod detail_showcase;
mod dynamic_reflection_probe;
mod extension_render_tests;
mod gpu_driven;
mod gtao_render_tests;
mod ibl;
mod ibl_render_tests;
mod lightmap_sh;
mod low_light_exposure;
mod material_coverage;
#[cfg(feature = "shader-reflect")]
mod material_shader_hot_reload;
mod motion_vectors;
mod mtoon_render_tests;
mod outline_render_tests;
mod pbr_tier2;
mod prepass;
mod presented_meshes;
mod previsibility_fields;
mod procedural_geometry;
mod raster;
mod reflections;
mod selective_bloom;
mod shading_render_tests;
mod shadows;
mod skinned_multi_mesh_gpu;
mod standard_material;
mod static_csm_cache_gpu;
mod transmissive_shadows;

use nara_render_core::gpu::GpuContext;
use std::sync::OnceLock;

// Share only equivalent device requests. Each test still owns its renderer and targets.
fn request_gpu() -> GpuContext {
    static GPU: OnceLock<GpuContext> = OnceLock::new();
    GPU.get_or_init(isolated_gpu).clone()
}

fn isolated_gpu() -> GpuContext {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .expect("native WGPU adapter");
    let adapter = gpu.adapter().get_info();
    println!("3D readback on {:?} ({})", adapter.backend, adapter.name);
    gpu
}

// The host pins the native backend and enables its offscreen pipeline cache.
fn offscreen_gpu() -> GpuContext {
    static GPU: OnceLock<GpuContext> = OnceLock::new();
    GPU.get_or_init(|| {
        nara_render_host::OffscreenRunner::request_gpu(
            Some(if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            }),
            None,
        )
        .unwrap()
    })
    .clone()
}
