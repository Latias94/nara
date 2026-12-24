#[cfg(all(
    feature = "wgpu",
    feature = "shader-reflect",
    not(target_family = "wasm")
))]
mod compute_graph;
#[cfg(feature = "wgpu")]
mod compute_prereflected;
#[cfg(all(feature = "wgpu", feature = "shader-reflect"))]
mod compute_uniformity;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
mod history_capacity;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
mod persistent_fields;
#[cfg(all(feature = "wgpu", feature = "runtime", not(target_family = "wasm")))]
mod renderer;
#[cfg(all(feature = "wgpu", feature = "runtime"))]
mod runtime;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
use nara_render_core as render_core;

#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
#[path = "../support/gpu.rs"]
mod gpu;

#[cfg(all(
    feature = "wgpu",
    feature = "image-runtime",
    feature = "debug-draw",
    not(target_family = "wasm")
))]
pub(crate) fn write_rgba8_png(
    path: impl AsRef<std::path::Path>,
    width: u32,
    height: u32,
    rgba: &[u8],
) {
    image::save_buffer_with_format(
        path,
        rgba,
        width,
        height,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .unwrap();
}
