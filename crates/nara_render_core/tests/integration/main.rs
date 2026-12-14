#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
mod compute_graph;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
mod offscreen_runner;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
mod persistent_fields;
mod render_graph;
#[cfg(all(feature = "wgpu", feature = "runtime", not(target_family = "wasm")))]
mod renderer;
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "material")]
mod shader_post_process;
#[cfg(feature = "shader-wesl")]
mod shader_wesl;
#[cfg(feature = "runtime")]
mod viewport_review;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
use nara_render_core as render_core;

#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
#[path = "../support/gpu.rs"]
mod gpu;
